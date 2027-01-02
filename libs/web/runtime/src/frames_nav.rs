#![forbid(unsafe_code)]
//! Iframe MIME sniffing, `javascript:` / `location` navigation, `beforeunload`,
//! and per-frame `AbortSignal.timeout` realm binding.
use crate::events_js::{dispatch, LiveEvent};
use crate::fetch_worker::NavFetchJob;
use crate::frames::{switch_frame, FrameState, MAX_IFRAME_DEPTH};
use crate::js_host::{field, report_throw, host_parts, with_host, HostAction, HostClass, WebHost};
use crate::scripts::ReadyState;
use crate::session::{about_blank, Events, PageSession};
use crate::shadow_js::node_id;
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{ErrorKind, JsContext, JsException, JsValue, ObjId, ObjectClass, PropFlags};
use makepad_web_dom::{Dom, Namespace, NodeId};
use makepad_web_net::{CrossOriginEmbedderPolicy, CrossOriginOpenerPolicy, Origin, Url};

#[path = "frames_image_doc.rs"]
pub(crate) mod image_doc;
pub(crate) use image_doc::{discover_frame_images, frame_image_arrived, sniff_mime};
mod joint_history;
pub(crate) use joint_history::{JointHistory, NextDocument, WindowHistory};
pub(crate) mod window_features;
use window_features::WindowFeatures;

#[derive(Clone, Copy)]
pub(crate) struct FrameJsRealm {
    pub realm_id: makepad_js::RealmId,
    pub window: ObjId,
    pub location: ObjId,
    pub parent_window: ObjId,
}

pub(crate) fn make_blank_doc_nodes(h: &mut WebHost) -> NodeId {
    let dom = &mut h.page.dom;
    let doc = dom.create_document();
    let html = dom.create_element(Namespace::Html, "html");
    let head = dom.create_element(Namespace::Html, "head");
    let body = dom.create_element(Namespace::Html, "body");
    for (p, c) in [(doc, html), (html, head), (html, body)] {
        let _ = dom.append_child(p, c);
    }
    // It has no doctype.
    dom.set_quirks_mode(doc, makepad_web_dom::QuirksMode::Quirks);
    h.detached_roots.insert(doc);
    doc
}

/// The document and load state exist even when scripts are disabled.
pub(crate) fn ensure_frame_static(h: &mut WebHost, iframe: NodeId) -> bool {
    if !h.is_in_active_doc(iframe) { return false; }
    if h.frames.by_iframe.get(&iframe).is_some_and(|f| f.active) { return true; }
    let parent_doc = h.owner_document(iframe);
    if h.frame_depth(parent_doc) >= MAX_IFRAME_DEPTH
        || h.page.dom.node_count().saturating_add(4) > h.config.max_dom_nodes { return false; }
    let doc = make_blank_doc_nodes(h);
    let url = about_blank();
    h.documents.urls.insert(doc, url.clone());
    h.documents.about_bases.insert(doc, h.document_base(parent_doc));
    let referrer_source = h.frame_referrer_source(Some(iframe), parent_doc);
    let referrer = referrer_source.0.as_ref().and_then(|u| makepad_web_net::compute_referrer(u, u, referrer_source.1));
    let mut load_id = h.frames.retired.next_load;
    let mut location_proxy = None;
    if let Some(old) = h.frames.by_iframe.remove(&iframe) {
        h.frames.by_doc.remove(&old.doc);
        if let Some(win) = old.window() { h.frames.by_window.remove(&win); }
        load_id = old.load_id;
        location_proxy = old.location_proxy;
    }
    let name = h.page.dom.get_attr(iframe, "name").unwrap_or("").to_owned();
    let initial_origin = h.document_origin(parent_doc);
    let initial_coep = h.document_coep(parent_doc);
    let anim_tag = h.alloc_anim_engine_tag();
    let serial = h.frames.joint.new_document();
    let state = FrameState {
        ancestor_origins: Vec::new(), error_page: false, nav_source: None, fragment_changes: Default::default(),
        responsive_opted_in: false, responsive_head_closed: true, needs_responsive_measure: false, last_non_responsive_size: None,
        iframe, doc, raf_serial: 0, js: None, location_proxy, url, origin: initial_origin, referrer, referrer_source, active: true, initial_document: true, processed: false,
        container_policy: h.container_policy(iframe), remote: None, inline_document: None,
        referrer_policy: h.document_referrer_policy(parent_doc), coep: initial_coep, load_id, counting_load: false, held_links: (0, 0), hidden: None, waits_for_frames: None,
        global_lex: Default::default(), parser: None, name, next: NextDocument::default(), document: serial, order: serial, srcdoc: None, pending_doc_url: None, blocking_script: None,
        defer_scripts: Default::default(), async_scripts: Default::default(), script_sources: Default::default(),
        pending_defer_drain: false, dcl_fired: true, charset_name: "UTF-8",
        open_serial: 0, firing_element_load: false, suppress_element_load: false,
        ready_state: ReadyState::Complete,
        timing: crate::page::NavTimingMarks { navigation_start_ms: h.clock.coarsened_now(), ..Default::default() }, loaded_key: None, window_reusable: true,
        render: Box::new(crate::frame_render::FrameRenderState::new(anim_tag)), modules: Default::default(),
    };
    h.frames.by_doc.insert(doc, iframe);
    h.frames.by_iframe.insert(iframe, state);
    let policy = h.doc_policy(parent_doc);
    h.documents.policies.insert(doc, policy);
    latch_popup_origin(h, iframe, doc);
    h.settle_agent_cluster(doc);
    let latched = h.document_origin(doc);
    let ancestors = crate::frame_proxy::ancestor_origins_of(h, iframe);
    let frame = h.frames.by_iframe.get_mut(&iframe).unwrap();
    frame.origin = latched;
    frame.ancestor_origins = ancestors;
    true
}

pub(crate) fn reset_frame_doc_static(h: &mut WebHost, iframe: NodeId, load_id: u64,
    url: Url, mime: &str, charset_name: &'static str, is_xml: bool) -> Option<NodeId> {
    let old = h.frames.by_iframe.get(&iframe)?;
    if !old.active || old.load_id != load_id || h.page.dom.node_count() >= h.config.max_dom_nodes { return None; }
    crate::frames::clear_cross_origin_size(h, iframe, &url);
    let old = h.frames.by_iframe.get(&iframe)?;
    let error_page = old.error_page;
    let parent_doc = h.owner_document(iframe);
    let policy = h.document_referrer_policy(parent_doc);
    let referrer = old.referrer_source.0.as_ref().and_then(|source| {
        let target = if url.scheme() == "about" { source } else { &url };
        makepad_web_net::compute_referrer(source, target, old.referrer_source.1)
    });
    // `about:blank` takes its origin and base from the document that navigated there, which
    // need not be the parent.
    let source = old.nav_source.filter(|&d| h.is_active_doc(d));
    let initiator = source.filter(|_| url.scheme() == "about" && url.path() == "blank");
    let mut seed = old.next.seed.clone().unwrap_or_else(|| crate::doc_policy::DocSeed {
        origin: initiator.map(|d| h.document_origin(d)), base: initiator.map(|d| h.document_base(d)),
        policy: h.inherited_policy(iframe, initiator.unwrap_or(parent_doc), &url), html: None, last_modified: None,
    });
    // What such an address holds came with no policy; a document that was here before keeps its own.
    if matches!(url.scheme(), "data" | "blob") && seed.origin.is_none() {
        seed.policy.csp = h.inherited_policy(iframe, source.unwrap_or(parent_doc), &url).csp;
    }
    let (old_doc, old_js) = (old.doc, old.js);
    let opener = h.frames.popups.contains_key(&iframe).then(|| (next_opener_policy(h, iframe, &url, &seed), old.initial_document, h.document_origin(old_doc)));
    // A sandboxed window shows no document that asks for a group of its own.
    if opener.as_ref().is_some_and(|((policy, _), ..)| *policy != CrossOriginOpenerPolicy::UnsafeNone)
        && (h.is_sandboxed(old_doc) || seed.policy.csp.sandbox.is_some()) {
        close_popup(h, iframe);
        return None;
    }
    let initial_origin = old.window_reusable.then(|| h.document_origin(old_doc));
    h.frames.by_doc.remove(&old_doc);
    h.documents.xml_steps.remove(&old_doc);
    h.documents.stopped_parsers.entry(old_doc).or_insert(crate::documents::ParserStop::Detached);
    h.events.detached_frame_docs.insert(old_doc);
    crate::gpu_bridge::release_document(h, old_doc);
    let doc = h.page.dom.create_document();
    h.detached_roots.insert(doc);
    h.documents.urls.insert(doc, url.clone());
    if url.scheme() == "about" {
        h.documents.about_bases.insert(doc, h.document_base(parent_doc));
    }
    if !mime.is_empty() { h.documents.types.insert(doc, mime.to_owned()); }
    if is_xml { h.documents.xml.insert(doc); h.documents.xml_documents.insert(doc); }
    h.frames.by_doc.insert(doc, iframe);
    let anim_tag = h.alloc_anim_engine_tag();
    h.frames.joint.document_replaced(iframe);
    let document = h.frames.joint.new_document();
    let container_policy = h.container_policy(iframe);
    let frame = h.frames.by_iframe.get_mut(&iframe)?;
    frame.container_policy = container_policy;
    frame.error_page = false;
    frame.nav_source = None;
    frame.srcdoc = seed.html;
    let next = std::mem::take(&mut frame.next);
    frame.document = next.document.unwrap_or(document);
    frame.pending_doc_url = None;
    frame.fragment_changes.clear();
    frame.responsive_opted_in = false;
    frame.responsive_head_closed = false;
    frame.needs_responsive_measure = false;
    frame.last_non_responsive_size = None;
    frame.remote = None;
    frame.inline_document = None;
    frame.doc = doc;
    frame.raf_serial = 0;
    frame.open_serial = 0;
    frame.url = url;
    frame.initial_document = false;
    frame.window_reusable = false;
    frame.referrer = referrer;
    frame.referrer_policy = policy;
    frame.charset_name = charset_name;
    frame.ready_state = ReadyState::Loading;
    frame.timing = crate::page::NavTimingMarks {
        navigation_start_ms: next.started_ms.unwrap_or_else(|| h.clock.coarsened_now()),
        ..Default::default()
    };
    frame.parser = None;
    frame.reset_scripts();
    *frame.render = crate::frame_render::FrameRenderState::new(anim_tag);
    h.documents.policies.insert(doc, seed.policy);
    if let Some(at) = seed.last_modified { h.documents.last_modified.insert(doc, at); }
    if error_page { h.documents.given_origins.insert(doc, makepad_web_net::Origin::opaque()); }
    else if let Some((origin, base)) = seed.origin.zip(seed.base) {
        // An initiator of the parent's origin leaves the origin the parent's, and in a sandbox
        // the document has one of its own.
        if origin != h.document_origin(parent_doc) && !h.in_opaque_sandbox(doc) { h.documents.given_origins.insert(doc, origin); }
        h.documents.about_bases.insert(doc, base);
    }
    h.frames.joint.set_state(doc, next.state);
    latch_popup_origin(h, iframe, doc);
    h.settle_agent_cluster(doc);
    let latched = h.document_origin(doc);
    let ancestors = crate::frame_proxy::ancestor_origins_of(h, iframe);
    let left_group = opener.is_some_and(|(policy, initial, from)| {
        let before = std::mem::replace(&mut h.frames.popups.get_mut(&iframe).unwrap().policy, policy);
        switches_group(initial, (before, &from), (policy, &latched))
    });
    if left_group { leave_group(h, iframe); }
    let keeps_window = !left_group && initial_origin.is_some_and(|initial| initial.same_origin(&latched));
    let frame = h.frames.by_iframe.get_mut(&iframe).unwrap();
    frame.origin = latched;
    frame.ancestor_origins = ancestors;
    if !keeps_window {
        (frame.js, frame.global_lex) = (None, Default::default());
        if let Some(js) = old_js { h.frames.by_window.remove(&js.window); }
        h.events.forget_frame(&mut h.page.dom, iframe);
        h.frames.retired.note();
    }
    h.frames.frame_fn_proxies.retain(|&(ctx, _), _| ctx != Some(iframe));
    h.frames.pending_images.remove(&iframe);
    h.drop_stale_fetches();
    Some(doc)
}

/// A document attached to nothing cannot inherit its origin through a containing element, so
/// those of a `window.open` window, and of the frames in it, are recorded.
fn latch_popup_origin(h: &mut WebHost, iframe: NodeId, doc: NodeId) {
    if crate::frame_proxy::top_context_of(h, Some(iframe)).is_none() { return; }
    let Some((url, initial)) = h.frames.by_iframe.get(&iframe).map(|f| (f.url.clone(), f.initial_document)) else { return };
    // No document created the first one of a `noopener` window.
    let orphaned = initial && h.frames.popups.get(&iframe).is_some_and(|p| p.features.noopener);
    // A popup keeps the sandboxing of the frame that opened it.
    let origin = if orphaned || h.in_opaque_sandbox(doc) {
        h.opaque_document_origin(doc)
    } else if url.scheme() == "about" {
        h.document_origin(h.owner_document(iframe))
    } else {
        match url.origin() {
            makepad_web_net::Origin::Opaque(_) => h.opaque_document_origin(doc),
            tuple => tuple,
        }
    };
    // An error page is opaque already.
    h.documents.given_origins.entry(doc).or_insert(origin);
}

/// A script sent an `<iframe>` without `src` or `srcdoc` somewhere before its initial
/// `about:blank` was announced. That document's `load` belonged to the insertion, before
/// any listener added since, so it is not fired late.
fn pass_initial_load(h: &mut WebHost, iframe: NodeId) {
    let dom = &h.page.dom;
    if dom.get_attr(iframe, "srcdoc").is_some() || dom.get_attr(iframe, "src").is_some_and(|s| !s.trim().is_empty()) { return; }
    let src = dom.get_attr(iframe, "src").map(|s| s.trim().to_owned());
    if let Some(frame) = h.frames.by_iframe.get_mut(&iframe).filter(|f| f.active && f.loaded_key.is_none() && !f.counting_load) {
        frame.loaded_key = Some((None, src));
        frame.window_reusable = false;
    }
}

pub(crate) fn navigate_iframe_job(session: &mut PageSession, iframe: NodeId, mut job: NavFetchJob, events: &mut Events) {
    if session.pending.is_some() || !session.ensure_frame_for_navigation(iframe) { return; }
    // That the page is a local file says nothing of the document that asks.
    if job.url.scheme() == "file" && job.origin.as_ref().is_some_and(|origin| !session.host.origin_opens_local_files(origin)) {
        job.allow_file = false;
    }
    // A `javascript:` URL runs in the document; only a string result replaces it.
    if job.url.scheme() == "javascript" {
        let frame = session.host.frames.by_iframe.get_mut(&iframe).unwrap();
        let source = frame.nav_source.take().unwrap_or(frame.doc);
        let load_id = frame.load_id;
        session.navigate_frame_javascript(iframe, load_id, source, job.url, events);
        return;
    }
    session.release_frame_load(iframe);
    // A navigation replaces the one a lazy frame still holds: its attributes count as loaded.
    let held = session.host.frames.lazy.remove(&iframe).map(|(key, _)| key);
    let frame = session.host.frames.by_iframe.get_mut(&iframe).unwrap();
    let about = |path: &str| job.url.scheme() == "about" && job.url.path() == path;
    // Only the `srcdoc` attribute makes an `about:srcdoc` document, and the history again.
    let srcdoc = about("srcdoc").then(|| frame.next.seed.as_ref().and_then(|s| s.html.clone()));
    let blank = job.method == "GET" && about("blank") && job.url.query().is_none();
    frame.error_page = matches!(srcdoc, Some(None));
    frame.load_id = frame.load_id.wrapping_add(1);
    frame.parser = None;
    frame.reset_scripts();
    frame.loaded_key = held;
    frame.referrer_source = (job.referrer.clone(), job.referrer_policy);
    let load_id = frame.load_id;
    session.host.frames.pending_images.remove(&iframe);
    if let Some(html) = srcdoc {
        session.install_frame_doc(iframe, load_id, html.as_deref().unwrap_or(""), job.url, "text/html", "UTF-8", false, None, events);
    } else if blank {
        session.install_frame_doc(iframe, load_id, "", job.url, "text/html", "UTF-8", false, None, events);
    } else if !session.submit_frame_doc(iframe, load_id, job, events) {
        // Never sent: the frame keeps no load key, so a later reconciliation may try again.
        if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe) { f.loaded_key = None; }
    }
}

impl Popup {
    /// What `window.closed` reads.
    pub(crate) fn is_closed(&self) -> bool {
        self.closing || self.closed
    }
}

/// The window a link or form of `node`'s document goes to: its name (`target` is the element's
/// own, else the document's `<base target>` applies) and the `window.open` features its `rel`
/// asks for. `target=_blank` withholds the opener unless the element asks for it.
pub(crate) fn element_window(h: &WebHost, node: NodeId, target: Option<&str>) -> (String, &'static str) {
    let dom = &h.page.dom;
    let doc = h.owner_document(node);
    let target = target.or_else(|| {
        dom.descendants(doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("base") && e.attr("target").is_some()))
            .and_then(|base| dom.get_attr(base, "target"))
    }).unwrap_or("").trim().to_owned();
    let rel = |keyword: &str| dom.get_attr(node, "rel").is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case(keyword)));
    let features = if rel("noreferrer") { "noreferrer" }
        else if rel("noopener") || target.eq_ignore_ascii_case("_blank") && !rel("opener") { "noopener" }
        else { "" };
    (target, features)
}

impl PageSession {
    /// A link or a GET form of `node`'s document that goes to a window of its own, where the
    /// embedder hosts windows: `window.open` with what the element says ([`element_window`]).
    /// `false` otherwise.
    pub(crate) fn open_link_window(&mut self, node: NodeId, target: Option<&str>, url: &Url, events: &mut Events) -> bool {
        if !self.host.frames.hosted_popups || self.js.is_none() { return false; }
        let (target, features) = element_window(&self.host, node, target);
        let href = url.to_string();
        let frame = self.node_frame(node);
        let previous = self.switch_realm(frame);
        let Some(js) = &mut self.js else { return false };
        let opened = js.with_context(Some(&mut self.host), |cx| {
            let mark = cx.root_mark();
            let args = [cx.vm.new_string(&href), cx.vm.new_string(&target), cx.vm.new_string(features)];
            for value in args { cx.root(value); }
            let result = window_open(cx, JsValue::UNDEFINED, &args);
            cx.root_reset(mark);
            result.map(|_| ())
        });
        self.switch_realm(previous);
        if let Err(error) = opened { self.report_error(error); }
        events.append(&mut self.host.events_out);
        self.after_turn(events);
        true
    }
}

impl PageSession {
    /// Unloads and discards a window that `close()` was called on; `true` for any such window,
    /// which navigates nowhere any more.
    pub(crate) fn discard_closing_popup(&mut self, iframe: NodeId, events: &mut Events) -> bool {
        let Some(popup) = self.host.frames.popups.get(&iframe).filter(|p| p.closing) else { return false };
        if !popup.closed {
            self.ask_before_unload(iframe, events);
            self.unload_frame_tree(iframe, events);
            let within = crate::frames::frames_within(&self.host, &[iframe]);
            if let Some(popup) = self.host.frames.popups.get_mut(&iframe) {
                popup.closed = true;
                crate::frames::disconnected_subtree(&mut self.host, iframe);
                self.host.frames.removed.retain(|&(f, _)| !within.contains(&f));
            }
        }
        true
    }

    /// Runs a `javascript:` URL in the frame's realm; `false` when it left the document as it was.
    pub(crate) fn navigate_frame_javascript(&mut self, iframe: NodeId, load_id: u64, asker: NodeId, url: Url, events: &mut Events) -> bool {
        // The source is everything after the scheme: a `?` or `#` belongs to it.
        let address = url.as_str();
        let code = crate::session::percent_decoded(address.split_once(':').map_or("", |(_, code)| code));
        // The policies that count are those of the document that asked, the parent for `src`.
        let reachable = |h: &WebHost| h.is_active_doc(asker) && h.frames.by_iframe.get(&iframe)
            .is_some_and(|f| f.active && f.load_id == load_id && h.scripts_allowed(f.doc))
            && crate::frame_proxy::contexts_same_origin_domain(h, h.frames.frame_of_doc(asker), Some(iframe));
        if !reachable(&self.host) { return false; }
        let element = (asker == self.host.owner_document(iframe)).then_some(iframe);
        let Some(code) = self.allowed_navigation_code(asker, element, code) else { return false };
        // The default policy can remove the container or replace the target.
        if !reachable(&self.host) { return false; }
        let target = self.host.frames.by_iframe[&iframe].doc;
        let same = self.host.csp(asker).zip(self.host.csp(target)).is_some_and(|(a, b)| std::sync::Arc::ptr_eq(a, b));
        if !same && !self.host.csp_allows_inline(None, target, None, crate::csp::Inline::Navigation, &format!("javascript:{code}")) { return false; }
        self.set_fuel(self.config.script_ops_budget);
        let Some(js) = &mut self.js else { return false };
        let result = js.with_context(Some(&mut self.host), |cx| {
            eval_in_frame_value(cx, iframe, &code, &address)
        });
        self.record_ops();
        let Ok(Some(html)) = result else { return false };
        let Some(doc_url) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active && f.load_id == load_id)
            .map(|f| f.url.clone()) else { return false };
        // The result takes the origin and the policies of the document it replaces.
        let h = &mut self.host;
        if let Some(doc) = h.frames.by_iframe.get(&iframe).map(|f| f.doc) {
            let seed = h.document_seed(doc);
            h.frames.by_iframe.get_mut(&iframe).unwrap().next.seed = Some(seed);
        }
        self.install_frame_doc(iframe, load_id, &html, doc_url, "text/html", "UTF-8", false, None, events);
        true
    }

    /// `hashchange` for a fragment navigation inside a frame.
    pub(crate) fn announce_fragment_change(&mut self, iframe: NodeId, events: &mut Events) {
        let Some((old, new)) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active)
            .and_then(|f| f.fragment_changes.pop_front()) else { return };
        self.host.scroll_frame_to_fragment(iframe);
        if old.fragment() != new.fragment() {
            let (old, new) = (old.as_str(), new.as_str());
            let urls = [("oldURL", &*old), ("newURL", &*new)];
            self.fire_frame_event(iframe, "HashChangeEvent", "hashchange", None, &urls, events);
        }
    }

    /// `pagehide` and `unload` at the windows of frames that were taken out of the document.
    pub(crate) fn unload_removed_frames(&mut self, events: &mut Events) {
        let removed = std::mem::take(&mut self.host.frames.removed);
        self.unload_detached_frames(&removed, events);
    }

    /// The same for each of `frames` still on the load it was listed with; a frame put
    /// back since has a new document, and the old window is gone.
    fn unload_detached_frames(&mut self, frames: &[(NodeId, u64)], events: &mut Events) {
        let frames: Vec<(NodeId, NodeId, u64)> = frames.iter().filter_map(|&(iframe, load_id)| {
            let frame = self.host.frames.by_iframe.get(&iframe).filter(|f| f.load_id == load_id)?;
            Some((iframe, frame.doc, load_id))
        }).collect();
        if frames.is_empty() { return; }
        self.host.frames.unloading = frames.iter().flat_map(|&(iframe, doc, _)| [iframe, doc]).collect();
        let outer = self.host.frames.terminating.len();
        self.host.frames.terminating.extend(frames.iter().map(|f| f.1));
        for (iframe, doc, load_id) in frames {
            let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { continue };
            let active = std::mem::replace(&mut frame.active, true);
            let detached = self.host.events.detached_frame_docs.remove(&doc);
            self.unload_frame_document(iframe, events);
            // What the handlers asked for goes out while the document still counts.
            self.after_turn(events);
            if let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.load_id == load_id) {
                frame.active = active;
                if detached { self.host.events.detached_frame_docs.insert(doc); }
            }
        }
        self.host.frames.unloading.clear();
        self.host.frames.terminating.truncate(outer);
    }

    /// The frame's document is about to be replaced: `pagehide`, then `unload`, at its window
    /// and then at those of the frames in it. An initial `about:blank` nothing showed yet just
    /// makes way.
    pub(crate) fn unload_frame_tree(&mut self, iframe: NodeId, events: &mut Events) {
        let frames = &self.host.frames.by_iframe;
        if frames.get(&iframe).is_none_or(|f| f.window_reusable) { return; }
        let within = crate::frames::frames_within(&self.host, &[iframe]);
        let loads: Vec<(NodeId, NodeId, u64)> = within.iter()
            .filter_map(|id| { let f = frames.get(id)?; Some((*id, f.doc, f.load_id)) }).collect();
        let outer = self.host.frames.terminating.len();
        self.host.frames.terminating.extend(loads.iter().map(|l| l.1));
        for (frame, _, load_id) in loads {
            // A handler before this one may have removed the frame.
            if self.host.frames.by_iframe.get(&frame).is_some_and(|f| f.active && f.load_id == load_id) {
                self.unload_frame_document(frame, events);
            }
        }
        self.host.frames.terminating.truncate(outer);
    }

    /// `pagehide`, then `unload`, at one window; its document becomes hidden between them.
    /// A navigation those handlers ask for is ignored.
    fn unload_frame_document(&mut self, iframe: NodeId, events: &mut Events) {
        for (interface, kind) in [("PageTransitionEvent", "pagehide"), ("Event", "visibilitychange"), ("Event", "unload")] {
            let queued = self.host.actions.len();
            if kind == "visibilitychange" {
                let Some(frame) = self.host.frames.by_iframe.get_mut(&iframe) else { return };
                let doc = frame.doc;
                if frame.hidden.replace(frame.load_id) != Some(frame.load_id) {
                    self.fire(Some(doc), kind, interface, true, false, Default::default(), events);
                }
            } else {
                self.dispatch_frame_event(iframe, interface, kind, None, &[], events);
            }
            let mut index = 0;
            self.host.actions.retain(|a| {
                index += 1;
                index <= queued || !matches!(a, HostAction::FrameNavigateUrl { iframe: f, .. } if *f == iframe)
            });
        }
    }

    /// `beforeunload` for a navigation of `iframe` that no script of the moment asks for.
    pub(crate) fn ask_before_unload(&mut self, iframe: NodeId, events: &mut Events) {
        self.run_js_task(events, |cx| fire_frame_beforeunload(cx, iframe));
    }

    /// One task at the frame's window; `popstate` carries `state` (JSON).
    pub(crate) fn fire_frame_event(&mut self, iframe: NodeId, interface: &str, kind: &str, state: Option<&str>,
        strings: &[(&str, &str)], events: &mut Events) {
        self.dispatch_frame_event(iframe, interface, kind, state, strings, events);
        self.after_turn(events);
    }

    fn dispatch_frame_event(&mut self, iframe: NodeId, interface: &str, kind: &str, state: Option<&str>,
        strings: &[(&str, &str)], events: &mut Events) {
        let Some(win) = self.host.frames.by_iframe.get(&iframe).filter(|f| f.active).and_then(|f| f.window()) else { return };
        self.run_js_task(events, |cx| {
            let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, Some(iframe))))?;
            let res = crate::web_apis::arrived_state(cx, win, state).and_then(|state| with_host(cx, |vm, h| {
                let (_, ev) = h.new_event(vm, interface, LiveEvent::new(kind, false, false, JsValue::NULL));
                let obj = ev.as_obj().unwrap();
                if kind == "popstate" { field(vm, obj, "state", state); }
                if interface == "PageTransitionEvent" { field(vm, obj, "persisted", JsValue::FALSE); }
                // The window hears these three with its document as their `target`.
                if matches!(kind, "pagehide" | "pageshow" | "unload") {
                    if let Some(doc) = h.frames.by_iframe.get(&iframe).map(|f| f.doc) {
                        let doc = h.wrap_node(vm, doc);
                        field(vm, obj, "target", doc);
                    }
                }
                for &(key, value) in strings {
                    let value = vm.new_string(value);
                    field(vm, obj, key, value);
                }
                Ok(ev)
            })).and_then(|ev| dispatch(cx, JsValue::from_obj(win), ev));
            let _ = with_host(cx, |vm, h| { switch_frame(vm, h, prev); Ok(()) });
            res
        });
    }
}

impl WebHost {
    /// Scrolls the frame's viewport to the target of its URL's `#fragment`, when it has one.
    pub(crate) fn scroll_frame_to_fragment(&mut self, iframe: NodeId) {
        let Some(fragment) = self.frames.by_iframe.get(&iframe).filter(|f| f.active)
            .and_then(|f| f.url.fragment()).map(str::to_owned) else { return };
        self.ensure_layout_for_js();
        let Some(frame) = self.frames.by_iframe.get(&iframe) else { return };
        self.show_fragment(frame.doc, &fragment, None);
    }
}

pub(crate) fn frame_base(dom: &Dom, doc: NodeId, url: &Url) -> Url {
    dom.descendants(doc)
        .filter(|&n| dom.is_element(n, Namespace::Html, "base"))
        .find_map(|n| dom.get_attr(n, "href"))
        .and_then(|href| Url::parse_with_base(href, url).ok())
        .unwrap_or_else(|| url.clone())
}

/// Evaluates classic script source inside `iframe`'s realm, returning `Some(s)`
/// when the script evaluates to a JS string value (used for `javascript:` URLs).
pub(crate) fn eval_in_frame_value(
    cx: &mut JsContext<'_>,
    iframe: NodeId,
    source: &str,
    filename: &str,
) -> JsResult<Option<String>> {
    let (prev, frame_realm) = with_host(cx, |vm, h| {
        let realm = h.frames.by_iframe.get(&iframe).and_then(|f| Some((f.doc, f.window()?)));
        Ok((switch_frame(vm, h, Some(iframe)), realm))
    })?;
    let vm = &mut *cx.vm;
    let name = vm.heap.alloc_string(filename.into());
    let compiled = makepad_js::parser::parse_script(source, &mut vm.atoms)
        .and_then(|(ast, root)| makepad_js::compiler::compile_script(&ast, root, &vm.atoms, &mut vm.heap, name));
    let value = match compiled {
        Ok(func) => {
            if let Some((doc, win)) = frame_realm {
                let _ = with_host(cx, |vm, h| { tag_func_tree(h, vm, func, doc, win); Ok(()) });
            }
            let vm = &mut *cx.vm;
            let script = vm.alloc_script_closure(func);
            let global = JsValue::from_obj(vm.global);
            cx.call(JsValue::from_obj(script), global, &[])
        }
        Err(e) => Err(vm.throw_error(ErrorKind::SyntaxError, &e.message)),
    };
    let report = match value {
        Err(JsException::Thrown(e)) => {
            let mark = cx.root_mark();
            cx.root(e);
            let r = report_throw(cx, e);
            cx.root_reset(mark);
            r.map(|()| None)
        }
        Ok(v) => Ok(v.as_str_id().map(|s| cx.vm.str_of(s).to_string())),
        Err(e) => Err(e),
    };
    let _ = with_host(cx, |vm, h| {
        switch_frame(vm, h, prev);
        Ok(())
    });
    report
}

/// Fires `beforeunload` at the window of `iframe`, whose document a navigation is about to
/// replace, and then at those of the frames in it.
pub(crate) fn fire_frame_beforeunload(cx: &mut JsContext<'_>, iframe: NodeId) -> JsResult<()> {
    let (frames, outer) = with_host(cx, |_, h| {
        let frames = crate::frames::frames_within(h, &[iframe]);
        let outer = h.frames.terminating.len();
        // A descendant's handler can also try to reopen an ancestor whose
        // navigation is unloading the whole subtree.
        for id in &frames {
            if let Some(frame) = h.frames.by_iframe.get(id) { h.frames.terminating.push(frame.doc); }
        }
        Ok((frames, outer))
    })?;
    let result = frames.into_iter().try_for_each(|frame| fire_beforeunload(cx, frame));
    with_host(cx, |_, h| { h.frames.terminating.truncate(outer); Ok(()) })?;
    result
}

fn fire_beforeunload(cx: &mut JsContext<'_>, iframe: NodeId) -> JsResult<()> {
    let setup = with_host(cx, |_, h| {
        let Some(frame) = h.frames.by_iframe.get(&iframe).filter(|f| f.active && !f.window_reusable) else {
            return Ok(None);
        };
        // A handler that navigates does not hear it again.
        if h.frames.in_beforeunload.contains(&iframe) { return Ok(None); }
        Ok(frame.window().map(JsValue::from_obj))
    })?;
    let Some(win) = setup else { return Ok(()) };
    let mark = cx.root_mark();
    cx.root(win);
    let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, Some(iframe))))?;
    // Made inside the frame: the event is that window's `BeforeUnloadEvent`.
    let ev = with_host(cx, |vm, h| {
        Ok(h.new_event(vm, "BeforeUnloadEvent", LiveEvent::new("beforeunload", false, true, JsValue::NULL)).1)
    })?;
    cx.root(ev);
    let _ = with_host(cx, |_, h| Ok(h.frames.in_beforeunload.insert(iframe)));
    let res = dispatch(cx, win, ev);
    let _ = with_host(cx, |vm, h| {
        h.frames.in_beforeunload.remove(&iframe);
        switch_frame(vm, h, prev);
        Ok(())
    });
    cx.root_reset(mark);
    res.map(|_| ())
}

/// Whether the frame's document is past its `load` and `pageshow`.
fn completely_loaded(h: &WebHost, iframe: NodeId) -> bool {
    h.frames.by_iframe.get(&iframe).is_some_and(|f| f.ready_state == ReadyState::Complete)
        && !h.frames.firing_load.contains(&iframe)
}

/// Handles `iframe.contentWindow.location.href = ...` / `assign` / `replace`.
pub(crate) fn set_frame_location(
    cx: &mut JsContext<'_>,
    loc_id: u64,
    text: &str,
    key: &str,
    replace: bool,
) -> JsResult<JsValue> {
    // A `Location` navigation replaces the entry of a document still loading, unless the user
    // asked for it.
    let replace = replace || with_host(cx, |_, h| {
        let asked = h.has_user_activation();
        if asked { h.frames.joint.pushing.insert(node_id(loc_id)); }
        Ok(!completely_loaded(h, node_id(loc_id)) && !asked)
    })?;
    navigate_frame_to(cx, loc_id, text, key, replace)
}

fn navigate_frame_to(
    cx: &mut JsContext<'_>,
    loc_id: u64,
    text: &str,
    key: &str,
    mut replace: bool,
) -> JsResult<JsValue> {
    let iframe = node_id(loc_id);
    let target_url = with_host(cx, |vm, h| {
        let caller_ctx = crate::frame_proxy::caller_context(vm, h);
        let same_origin = crate::frame_proxy::contexts_same_origin_domain(h, caller_ctx, Some(iframe));
        if !same_origin && key != "href" {
            return Err(crate::frame_proxy::security_error_in_caller(vm, h, "Blocked writing a cross-origin Location property"));
        }
        let Some(frame) = h.frames.by_iframe.get(&iframe).filter(|f| f.active) else {
            return Ok(None);
        };
        if frame.initial_document { replace = true; }
        if h.frames.in_beforeunload.contains(&iframe) { return Ok(None); }
        let old = frame.url.clone();
        // A relative URL resolves against the calling script's document, not the target's.
        let caller_doc = crate::frame_proxy::context_doc(h, caller_ctx).unwrap_or(h.page.doc);
        let base = crate::frame_proxy::entry_base(vm, h);
        let Some(u) = crate::web_apis::location_target(vm, h, &old, &base, key, text)? else { return Ok(None) };
        // Script of another origin runs no code here, and is not told.
        if !same_origin && u.scheme() == "javascript" { return Ok(None); }
        if u.scheme() == "file" && !h.opens_local_files(caller_doc) {
            return Err(h.dom_exception(vm, "SecurityError", "Local file navigation is disallowed"));
        }
        Ok(Some((old, u, caller_doc)))
    })?;
    let Some((old, u, source)) = target_url else { return Ok(JsValue::UNDEFINED) };
    // The same document with a fragment is a place in it, not another load.
    let fragment_only = u.fragment().is_some() && old.eq_excluding_fragment(&u);
    if key == "hash" || fragment_only {
        // Setting `hash` to what it already is does nothing.
        if key == "hash" && u.fragment() == old.fragment() { return Ok(JsValue::UNDEFINED); }
        with_host(cx, |_, h| {
            h.frames.joint.pushing.remove(&iframe);
            let push = !replace && old != u;
            if let Some(frame) = h.frames.by_iframe.get_mut(&iframe) {
                frame.url = u.clone();
                frame.nav_source = None;
                frame.fragment_changes.push_back((old.clone(), u.clone()));
                h.documents.urls.insert(frame.doc, u.clone());
            }
            h.change_frame_state(iframe, old, None, push);
            h.actions.push(HostAction::FrameNavigateUrl { iframe, source, url: u });
            // Script sees the new position as soon as the setter returns.
            h.scroll_frame_to_fragment(iframe);
            Ok(())
        })?;
        crate::web_apis::fire_fragment_popstate(cx, Some(iframe))?;
        return Ok(JsValue::UNDEFINED);
    }
    if u.scheme() != "javascript" { fire_frame_beforeunload(cx, iframe)?; }
    let (_, h) = host_parts(cx)?;
    if replace { h.frames.joint.replacing.insert(iframe); }
    pass_initial_load(h, iframe);
    h.actions.push(HostAction::FrameNavigateUrl { iframe, source, url: u });
    Ok(JsValue::UNDEFINED)
}

/// The VM has already created the intrinsics and cloned the WebIDL interfaces.
/// Only constructors that register DOM ownership need specialized callbacks.
pub(crate) fn install_frame_constructors(vm: &mut Vm, h: &mut WebHost, root: ObjId, window: ObjId, _iframe: NodeId, doc: NodeId) {
    // Direct calls (including indirect eval and Function) enter this realm without switch_frame.
    vm.global = window;
    // The global's data properties are already installed. Copy lazy WebIDL accessors
    // without invoking them, so they initialize on the child Window.
    for &(key, slot, _) in &h.frames.pristine_root_props {
        if !matches!(slot, SlotValue::Accessor { .. }) { continue; }
        if let Some((SlotValue::Accessor { get, set }, flags)) = vm.get_own(root, key) {
            if let Some(g) = get { vm.define_accessor(window, key, g, true, flags); }
            if let Some(s) = set { vm.define_accessor(window, key, s, false, flags); }
        }
    }
    // One entry per realm covers ordinary listener objects and the VM's function realms.
    h.frames.obj_realms.insert(vm.realm.object_proto, (doc, window));
    for name in ["ArrayBuffer", "Uint8Array"] {
        if let Some(proto) = crate::js_host::own(vm, root, name).as_obj()
            .and_then(|ctor| crate::js_host::own(vm, ctor, "prototype").as_obj())
        {
            h.frames.frame_protos.insert((doc, name), proto);
        }
    }
    for (name, cb) in [
        ("EventTarget", frame_new_event_target as makepad_js::NativeCallback),
        ("Text", frame_new_text as makepad_js::NativeCallback),
        ("Comment", frame_new_comment as makepad_js::NativeCallback),
    ] {
        let ctor = vm.new_native_fn(name, 0, cb, true);
        let proto = h.proto(vm, name);
        if let Some(original) = crate::js_host::own(vm, h.frames.realm_base_global(vm), name).as_obj() {
            vm.set_object_proto(ctor, vm.object_proto(original));
        }
        vm.define_value(ctor, makepad_js::Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
        vm.define_value(proto, makepad_js::Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
        let k = vm.atoms.intern(name);
        vm.define_value(window, k, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    }
}

pub(crate) fn complete_frame_load(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    load_id: u64,
    win: Option<ObjId>,
    page_doc: u64,
    events: &mut Events,
) {
    // A frame still fetching its document holds its parent's `load` back.
    let Some((doc, serial)) = session.host.frames.by_iframe.get(&iframe)
        .filter(|f| f.active && f.load_id == load_id).map(|f| (f.doc, f.open_serial)) else { return };
    if session.host.documents.open_parsers.contains_key(&doc) { return; }
    let waits = holds_frames_back(&session.host, doc);
    if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe) { f.waits_for_frames = waits.then_some(load_id); }
    if waits { return; }
    // Once per document, after parsing, the deferred and async scripts and `DOMContentLoaded`.
    if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe).filter(|f| {
        f.active && f.load_id == load_id && f.ready_state != ReadyState::Complete && f.parser.is_none()
            && f.defer_scripts.is_empty() && f.async_scripts.is_empty() && f.dcl_fired && !f.modules.has_script_loads() && !f.waits_for_links()
    }) {
        f.ready_state = ReadyState::Complete;
        f.timing.complete(session.host.clock.now());
        if f.responsive_opted_in {
            f.needs_responsive_measure = true;
            session.host.dirty.layout = true;
        }
    } else { return; }
    session.fire_readiness_change(doc, crate::documents::DocumentPhase::Loaded, events);
    if session.document != page_doc || !session.host.frames.by_iframe.get(&iframe)
        .is_some_and(|f| f.active && f.load_id == load_id && f.open_serial == serial) { return; }
    follow_frame_refresh(&mut session.host, iframe);
    session.host.scroll_frame_to_fragment(iframe);
    if let Some(win) = win {
        session.host.frames.firing_load.insert(iframe);
        if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe) { f.timing.load_start(session.host.clock.now()); }
        fire_frame_window_load(session, iframe, win, events);
        // `pageshow` is the same task as `load`, unless a `load` handler removed the frame.
        if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe)
            .filter(|f| session.document == page_doc && f.active && f.load_id == load_id && f.open_serial == serial) {
            f.timing.load_end(session.host.clock.now());
            session.fire_frame_event(iframe, "PageTransitionEvent", "pageshow", None, &[], events);
        }
        // A form the loading document submits replaces its entry, though it is sent later.
        let h = &mut session.host;
        if h.page.pending_form_submits.iter().any(|s| h.frames.frame_of_doc(h.owner_document(s.form)) == Some(iframe)) {
            h.frames.joint.replacing.insert(iframe);
        }
        session.host.frames.firing_load.remove(&iframe);
    }
    if session.document != page_doc { return; }
    // A frame already on its way to another document delays the element's `load` to that one.
    if session.host.frames.by_iframe.get(&iframe).is_some_and(|f| f.active && f.load_id == load_id && f.open_serial == serial)
        && !leaving_document(&session.host, iframe) {
        session.release_frame_load(iframe);
        session.fire_frame_element_load(iframe, events);
        resume_waiting_frames(session, events);
    }
}

/// Whether a navigation that will fetch another document for `iframe` waits to start.
pub(crate) fn leaving_document(h: &WebHost, iframe: NodeId) -> bool {
    let Some(frame) = h.frames.by_iframe.get(&iframe) else { return false };
    h.actions.iter().any(|a| matches!(a, HostAction::FrameNavigateUrl { iframe: f, url, .. } if *f == iframe
            && matches!(url.scheme(), "http" | "https" | "data")
            && (url.fragment().is_none() || !url.eq_excluding_fragment(&frame.url))))
        || h.page.pending_form_submits.iter().any(|s| h.frames.frame_of_doc(h.owner_document(s.form)) == Some(iframe)
            && h.page.dom.get_attr(s.form, "target").is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("_self"))
            && !h.page.dom.get_attr(s.form, "method").is_some_and(|m| m.eq_ignore_ascii_case("dialog")))
}

fn holds_frames_back(h: &WebHost, doc: NodeId) -> bool {
    h.frames.by_iframe.values().any(|c| c.active && c.counting_load && h.owner_document(c.iframe) == doc)
        // An inserted frame whose fetch has not been asked for yet counts too.
        || h.actions.iter().any(|a| matches!(a, HostAction::FrameNavigate(c) if h.owner_document(*c) == doc
            && h.is_in_active_doc(*c) && h.page.dom.get_attr(*c, "src").is_some_and(|s| !s.is_empty() && !s.starts_with("about:"))))
}

/// Completes the frames whose last child frame has loaded, failed or gone.
pub(crate) fn resume_waiting_frames(session: &mut PageSession, events: &mut Events) {
    let page_doc = session.document;
    let h = &session.host;
    let ready: Vec<(NodeId, u64)> = h.frames.by_iframe.iter()
        .filter_map(|(&iframe, f)| f.waits_for_frames.filter(|_| !holds_frames_back(h, f.doc)).map(|load_id| (iframe, load_id)))
        .collect();
    for (iframe, load_id) in ready {
        if session.document != page_doc { return; }
        if let Some(f) = session.host.frames.by_iframe.get_mut(&iframe) { f.waits_for_frames = None; }
        session.finish_frame_load(iframe, load_id, page_doc, events);
    }
}

fn fire_frame_window_load(
    session: &mut crate::session::PageSession,
    iframe: NodeId,
    win: ObjId,
    events: &mut Events,
) {
    session.set_fuel(session.config.turn_ops_budget);
    let Some(js) = &mut session.js else { return };
    let result = js.with_context(Some(&mut session.host), |cx| {
        let prev = with_host(cx, |vm, h| Ok(switch_frame(vm, h, Some(iframe))))?;
        let res = (|| {
            let ev = with_host(cx, |vm, h| {
                Ok(h.new_event(vm, "Event", LiveEvent::new("load", false, false, JsValue::NULL)).1)
            })?;
            dispatch(cx, JsValue::from_obj(win), ev)
        })();
        let _ = with_host(cx, |vm, h| { switch_frame(vm, h, prev); Ok(()) });
        res
    });
    session.record_ops();
    if let Err(e) = result { session.report_error(e); }
    session.microtasks(events);
    session.after_turn(events);
}

fn tag_lazy_children(cx: &mut JsContext<'_>, parent: makepad_js::value::FuncId) {
    let Some(h) = cx.host.as_deref_mut().and_then(|host| host.as_any_mut())
        .and_then(|a| a.downcast_mut::<WebHost>()) else { return };
    let Some(&(doc, win)) = h.frames.func_realms.get(&parent) else { return };
    tag_functions(h, cx.vm, &cx.vm.heap.func(parent).children, doc, win);
}

pub(crate) fn tag_func_tree(h: &mut WebHost, vm: &mut Vm, root: makepad_js::value::FuncId, doc: NodeId, win: ObjId) {
    vm.lazy_children_hook = Some(tag_lazy_children);
    tag_functions(h, vm, &[root], doc, win);
}

fn tag_functions(h: &mut WebHost, vm: &Vm, roots: &[makepad_js::value::FuncId], doc: NodeId, win: ObjId) {
    let mut stack = roots.to_vec();
    while let Some(fid) = stack.pop() {
        if h.frames.func_realms.insert(fid, (doc, win)).is_none() {
            stack.extend_from_slice(&vm.heap.func(fid).children);
        }
    }
}

pub(crate) fn callback_realm(vm: &Vm, h: &WebHost, mut obj: ObjId) -> Option<(NodeId, ObjId)> {
    // Follow the immutable function targets without invoking user-defined traps.
    loop {
        match vm.object_class(obj) {
            ObjectClass::BoundFn => obj = vm.bound_fn_parts(obj)?.0,
            ObjectClass::Proxy => {
                if let Some(target) = vm.proxy_info(obj)?.target {
                    obj = target;
                } else {
                    // Revocation clears the target but preserves the proxy's creation realm.
                    let rid = vm.fn_realm_of(obj);
                    return h.frames.obj_realms.get(&vm.realm_ref(rid).object_proto).copied();
                }
            }
            ObjectClass::Closure | ObjectClass::NativeFn => {
                let rid = vm.fn_realm_of(obj);
                return h.frames.obj_realms.get(&vm.realm_ref(rid).object_proto).copied();
            }
            ObjectClass::Ordinary => return h.frames.obj_realms.get(&vm.object_proto(obj)?).copied(),
            _ => return None,
        }
    }
}

/// Resolves the relevant `(doc, window)` realm of an event listener (function or `{ handleEvent }` object)
/// without invoking getters.
pub(crate) fn listener_realm(vm: &mut Vm, h: &WebHost, cb: ObjId) -> Option<(NodeId, ObjId)> {
    if let Some(r) = callback_realm(vm, h, cb) {
        return Some(r);
    }
    if !vm.is_callable(JsValue::from_obj(cb)) && !vm.is_proxy(cb) {
        let atom = vm.atoms.intern("handleEvent");
        if let Some((SlotValue::Data(v), _)) = vm.get_own(cb, atom) {
            if let Some(he) = v.as_obj() {
                if let Some(r) = callback_realm(vm, h, he) {
                    return Some(r);
                }
            }
        }
    }
    None
}

/// Returns the document of the innermost JS caller frame (if running inside an iframe closure),
/// falling back to the active iframe.
pub(crate) fn caller_doc(vm: &Vm, h: &WebHost) -> Option<NodeId> {
    crate::frame_proxy::caller_context(vm, h).map(|f| h.frames.by_iframe.get(&f).map_or(f, |st| st.doc))
}

pub(crate) fn realm_doc(vm: &Vm, h: &WebHost) -> Option<NodeId> {
    crate::frame_proxy::current_frame_realm(vm, h).map(|realm| realm.doc)
}

/// The origin of the running native's own document, which keys what it stores: the documents of
/// one page share the page's host and its subsystems, not its origin.
pub(crate) fn realm_origin(vm: &Vm, h: &WebHost) -> Origin {
    h.document_origin(realm_doc(vm, h).unwrap_or(h.page.doc))
}

/// The object the current window keeps under `key`, made the first time it is asked for.
pub(crate) fn window_object(vm: &mut Vm, h: &mut WebHost, key: &'static str, make: impl FnOnce(&mut Vm, &mut WebHost) -> ObjId) -> ObjId {
    let doc = realm_doc(vm, h).unwrap_or(h.page.doc);
    if let Some(&object) = h.frames.frame_protos.get(&(doc, key)) { return object; }
    let object = make(vm, h);
    h.frames.frame_protos.insert((doc, key), object);
    object
}

fn frame_new_event_target(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let fallback = with_host(cx, |vm, h| Ok(h.proto(vm, "EventTarget")))?;
    if cx.vm.native_new_target.is_undefined() {
        return Err(cx.vm.type_error("EventTarget requires new"));
    }
    let proto = cx.prototype_for_new(cx.vm.native_new_target, fallback)?;
    let (vm, h) = host_parts(cx)?;
    let doc = realm_doc(vm, h).unwrap_or(h.page.doc);
    let id = h.fresh_id();
    h.host_event_targets.insert(id, Vec::new());
    h.events.target_owner_frame.insert(id, doc);
    Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, vec![]))
}

fn frame_new_text(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = if a.is_empty() || a[0].is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    let (vm, h) = host_parts(cx)?;
    let doc = realm_doc(vm, h).unwrap_or(h.page.doc);
    crate::dom_bindings::reserve(vm, h, 1)?;
    let n = h.page.dom.create_text(&text);
    h.own_detached(n, doc);
    Ok(h.wrap_node(vm, n))
}

fn frame_new_comment(cx: &mut JsContext<'_>, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let text = if a.is_empty() || a[0].is_undefined() { String::new() } else { cx.to_string(a[0])?.to_string() };
    let (vm, h) = host_parts(cx)?;
    let doc = realm_doc(vm, h).unwrap_or(h.page.doc);
    crate::dom_bindings::reserve(vm, h, 1)?;
    let n = h.page.dom.create_comment(&text);
    h.own_detached(n, doc);
    Ok(h.wrap_node(vm, n))
}

/// Installs `window.location` as an accessor on a child iframe window so
/// `frames[0].location = "..."` navigates the iframe instead of overwriting the property.
pub(crate) fn install_frame_location_accessor(vm: &mut Vm, window: ObjId, _location: JsValue, _iframe: NodeId) {
    crate::js_host::accessor(
        vm,
        window,
        "location",
        Some(crate::web_apis::get_location),
        Some(|cx, t, a| {
            let window = crate::window_attributes::receiver(cx, t, false)?;
            let iframe = with_host(cx, |_, h| Ok(h.frames.by_window.get(&window).copied()))?;
            let Some(iframe) = iframe else { return Ok(JsValue::UNDEFINED) };
            let text = cx.to_string(crate::js_host::arg(a, 0))?.to_string();
            set_frame_location(cx, u64::from(iframe.0.get()), &text, "href", false)
        }),
    );
}

/// Cancels pending loads/fetches for `window.stop()` of the page, or of a frame: the document
/// on its way there is dropped, and what the shown one still loads.
pub(crate) fn stop_window(session: &mut crate::session::PageSession, frame: Option<NodeId>) {
    if let Some(iframe) = frame {
        for id in crate::frames::frames_within(&session.host, &[iframe]) {
            session.abandon_frame_load(id);
            let Some(frame) = session.host.frames.by_iframe.get_mut(&id) else { continue };
            if session.host.documents.stopped_parsers.get(&frame.doc) == Some(&crate::documents::ParserStop::Aborted)
                && frame.parser.take().is_some() {
                session.host.documents.xml_steps.remove(&frame.doc);
                frame.reset_scripts();
                frame.ready_state = crate::scripts::ReadyState::Complete;
                session.release_frame_load(id);
            }
        }
        return;
    }
    let parsing = session.drop_parser_and_scripts();
    session.host.page.dom_tasks.retain(|task| !matches!(task, crate::events_extra::DomTask::ScriptError(_)));
    session.host.xhrs.abort_inflight_on_stop(&session.worker, None);
    if parsing || session.streaming_document.is_some() {
        session.cancel_page_requests();
        session.host.ready_state = crate::scripts::ReadyState::Complete;
        session.host.xhrs.navigation = Some(session.nav_id);
    }
}

/// A style sheet (or `@import`) of an iframe's document arrived: the frame restyles.
pub(crate) fn complete_frame_stylesheet(
    session: &mut crate::session::PageSession,
    iframe_id: u64,
    load_id: u64,
    requested: &Url,
    result: Result<crate::fetch_worker::DecodedPayload, String>,
    events: &mut Events,
) {
    session.outstanding = session.outstanding.saturating_sub(1);
    let sheet = match result {
        Ok(crate::fetch_worker::DecodedPayload::Bytes { bytes, content_type, final_url, .. }) => {
            session.stats.stylesheets_loaded += 1;
            Some((crate::charset::decode_css(&bytes, content_type.as_deref()), final_url))
        }
        Err(err) => {
            crate::session::console(events, format!("{requested}: {err}"));
            None
        }
        Ok(_) => None,
    };
    let iframe = node_id(iframe_id);
    let upgraded = session.host.frames.by_iframe.get(&iframe).and_then(|f| session.host.csp(f.doc)).is_some_and(|csp| csp.enforces("upgrade-insecure-requests"));
    let Some(frame) = session.host.frames.by_iframe.get_mut(&iframe).filter(|f| f.active && f.load_id == load_id) else { return };
    frame.needs_responsive_measure |= frame.responsive_opted_in;
    if upgraded && requested.scheme() == "https" {
        // The document may have named it with the address that was made secure.
        let mut named = requested.clone();
        named.set_protocol("http:");
        frame.render.sheet_arrived(&named, sheet.clone());
    }
    frame.render.sheet_arrived(requested, sheet);
    session.host.dirty.layout = true;
}

#[test]
fn deferred_descendants_inherit_iframe_realm() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let mut page = PageSession::with_transport(
        Size::new(240., 120.), Default::default(), makepad_web_net::MockTransport::default(),
    );
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.test/".into(),
        html: "<iframe srcdoc='<body></body>'></iframe>".into(),
    }, &mut FixedTextMeasurer);
    let (&iframe, frame) = page.host.frames.by_iframe.iter().next().unwrap();
    let realm = (frame.doc, frame.window().unwrap());
    let js = page.js.as_mut().unwrap();
    js.with_context(Some(&mut page.host), |cx| {
        let source = "function outer() { return function inner() { return () => 'ok'; }; } outer()()()";
        let value = eval_in_frame_value(cx, iframe, source, "realm.js")?;
        assert_eq!(value.as_deref(), Some("ok"));
        with_host(cx, |vm, host| {
            let functions = &host.frames.func_realms;
            let mut id = *functions.keys().find(|&&id| {
                let code = vm.heap.func(id);
                vm.heap.str(code.source_name) == "realm.js" && vm.heap.str(code.name_str) == "outer"
            }).expect("tagged outer function");
            for _ in 0..2 {
                id = vm.heap.func(id).children[0];
                assert_eq!(functions.get(&id), Some(&realm));
            }
            Ok(())
        })
    }).unwrap();
}

// ----- auxiliary browsing contexts -----

/// A window `window.open` made: a frame no document contains, so it is a top-level context
/// of its own, with its own session history.
pub(crate) struct Popup {
    /// The browsing context that opened it (`None` = the page).
    pub(crate) opener: Option<NodeId>,
    disowned: bool,
    /// The opener policy of the document it shows.
    policy: OpenerPolicy,
    /// The closed window that stands for it where it was known, once it left for a group of its own.
    left: Option<NodeId>,
    pub(crate) features: WindowFeatures,
    no_referrer: bool,
    /// `close()` was called; the window is discarded in a task of its own.
    closing: bool,
    pub(crate) closed: bool,
    pub(crate) history: WindowHistory,
}

/// An opener policy, and whether it and the embedder policy isolate the document
/// (HTML §7.1.3, "same-origin-plus-COEP").
type OpenerPolicy = (CrossOriginOpenerPolicy, bool);

/// The opener policy a window takes that `doc` opens or sends to a document without a response:
/// the one of its top-level document, when they are of one origin.
fn opener_policy(h: &WebHost, doc: NodeId) -> OpenerPolicy {
    let top = crate::frame_proxy::top_context_of(h, h.frames.frame_of_doc(doc));
    let Some(top_doc) = crate::frame_proxy::context_doc(h, top) else { return OpenerPolicy::default() };
    if !h.document_origin(doc).same_origin(&h.document_origin(top_doc)) { return OpenerPolicy::default(); }
    window_policy(h, top)
}

/// The opener policy of the document of a top-level window, the page's own for `None`.
fn window_policy(h: &WebHost, top: Option<NodeId>) -> OpenerPolicy {
    match top {
        None => isolation(h.doc_policy(h.page.doc).csp.opener, h.page.coep),
        Some(popup) => h.frames.popups.get(&popup).map_or_else(OpenerPolicy::default, |p| p.policy),
    }
}

fn isolation(opener: CrossOriginOpenerPolicy, embedder: CrossOriginEmbedderPolicy) -> OpenerPolicy {
    (opener, opener == CrossOriginOpenerPolicy::SameOrigin && embedder != CrossOriginEmbedderPolicy::UnsafeNone)
}

/// The opener policy of the document at `url` that window `popup` is about to show.
fn next_opener_policy(h: &WebHost, popup: NodeId, url: &Url, seed: &crate::doc_policy::DocSeed) -> OpenerPolicy {
    let frame = &h.frames.by_iframe[&popup];
    match url.scheme() {
        "about" | "blob" | "data" => opener_policy(h, frame.nav_source.filter(|&d| h.is_active_doc(d)).unwrap_or(h.owner_document(popup))),
        // Only a response has a policy of its own: an error page, or the result of a
        // `javascript:` URL, goes by what it replaces.
        _ if frame.error_page || frame.next.seed.is_none() || seed.origin.is_some() => h.frames.popups[&popup].policy,
        _ => isolation(seed.policy.csp.opener, frame.coep),
    }
}

/// Whether a window goes to a browsing context group of its own when a document of `to` follows
/// one of `from` in it, the first one the window had when `initial` (HTML §7.1.3.2).
fn switches_group(initial: bool, (old, from): (OpenerPolicy, &Origin), (new, to): (OpenerPolicy, &Origin)) -> bool {
    use CrossOriginOpenerPolicy::*;
    if initial && new.0 == NoopenerAllowPopups { return true; }
    if initial && new.0 == UnsafeNone && matches!(old.0, SameOriginAllowPopups | NoopenerAllowPopups) { return false; }
    old != new || old.0 != UnsafeNone && !from.same_origin(to)
}

/// Puts the window `popup` in a browsing context group of its own. It loses its opener and its
/// name, and whoever knew it knows a closed window from now on.
fn leave_group(h: &mut WebHost, popup: NodeId) {
    let left = h.page.dom.create_element(Namespace::Html, "iframe");
    let owner = h.owner_document(popup);
    h.own_detached(left, owner);
    let _ = h.page.dom.remove_attr(popup, "name");
    let frames = &mut h.frames;
    if let Some(frame) = frames.by_iframe.get_mut(&popup) { frame.name.clear(); }
    let state = frames.popups.get_mut(&popup).expect("a window `open` made");
    let closed = Popup { opener: state.opener, disowned: true, policy: state.policy, left: None, features: state.features,
        no_referrer: false, closing: true, closed: true, history: WindowHistory::default() };
    (state.disowned, state.features.noopener, state.left) = (true, true, Some(left));
    frames.popups.insert(left, closed);
    frames.openers.remove(&popup);
    let openers = frames.popups.values_mut().map(|p| &mut p.opener).chain(frames.openers.values_mut());
    for opener in openers.filter(|o| **o == Some(popup)) { *opener = Some(left); }
}

/// The closed window that takes the place of `popup` where it was known, once.
pub(crate) fn take_left(h: &mut WebHost, popup: NodeId) -> Option<NodeId> { h.frames.popups.get_mut(&popup)?.left.take() }

/// What `window.open` does once its target is known.
enum Opened {
    /// The browser's job: a tab the user sees, or a navigation of the page itself.
    Host(String),
    Null,
    /// The page itself, which stays where it is.
    Page,
    /// An existing frame or window, navigated when a URL was given.
    Existing(NodeId, Option<Url>),
    Popup(Option<NodeId>, NodeId, Url),
}

/// `window.open(url, target, features)`. When the session hosts popups, a new window that
/// keeps its opener lives here and the opener gets its `WindowProxy`; otherwise, and with
/// `noopener`, it is a tab of the browser's.
pub(crate) fn window_open(cx: &mut JsContext<'_>, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let source = with_host(cx, |vm, h| Ok(crate::frame_proxy::require_same_origin_window(vm, h, t)?.0))?;
    let mut string_arg = |index, default: &str| -> JsResult<String> {
        let value = crate::js_host::arg(a, index);
        if value.is_undefined() { Ok(default.to_string()) } else { Ok(cx.to_string(value)?.to_string()) }
    };
    let (text, target, features_text) = (string_arg(0, "")?, string_arg(1, "_blank")?, string_arg(2, "")?);
    let target = if target.is_empty() { "_blank".to_string() } else { target };
    let mut features = WindowFeatures::parse(&features_text);
    let (caller, hosted, source, opened) = with_host(cx, |vm, h| {
        let caller = crate::frame_proxy::caller_context(vm, h);
        if !h.frames.terminating.is_empty() { return Ok((caller, h.frames.hosted_popups, None, Opened::Null)); }
        // `_self`, `_parent`, `_top` and a new window's opener are those of the window `open`
        // was called on; the address and referrer are those of the entry script's document.
        let entry = crate::frame_proxy::entry_context(vm, h);
        let entry_doc = crate::frame_proxy::context_doc(h, entry).unwrap_or(h.page.doc);
        let url = if text.is_empty() { None } else {
            Some(Url::parse_with_base(&text, &h.document_base(entry_doc))
                .map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid window URL"))?)
        };
        if url.as_ref().is_some_and(|u| u.scheme() == "file") && !h.opens_local_files(entry_doc) {
            return Err(h.dom_exception(vm, "SecurityError", "A web document cannot open a local file"));
        }
        let host = || Opened::Host(url.as_ref().map_or_else(String::new, Url::to_string));
        let existing = |ctx: Option<NodeId>| match ctx {
            Some(frame) => Opened::Existing(frame, url.clone()),
            None if url.is_none() => Opened::Page,
            None => host(),
        };
        let keyword = target.to_ascii_lowercase();
        let opened = match keyword.as_str() {
            "_self" => existing(source),
            "_parent" => existing(crate::frame_proxy::parent_context_of(h, source)),
            "_top" => existing(crate::frame_proxy::top_context_of(h, source)),
            _ => {
                let named = (keyword != "_blank").then(|| named_window(h, source, &target)).flatten();
                // The flags of every frame above hold too, and those of a document's own policy.
                let sandboxed = !h.sandbox_allows(crate::frame_proxy::context_doc(h, source).unwrap_or(h.page.doc), "allow-popups");
                if let Some(frame) = named { Opened::Existing(frame, url.clone()) }
                else if sandboxed { Opened::Null }
                else if !h.frames.hosted_popups { host() }
                else { Opened::Popup(source, entry_doc, url.clone().unwrap_or_else(about_blank)) }
            }
        };
        Ok((caller, h.frames.hosted_popups, source, opened))
    })?;
    match opened {
        Opened::Null => Ok(JsValue::NULL),
        Opened::Page => with_host(cx, |vm, h| Ok(crate::frame_proxy::window_ref_for(vm, h, None, caller).map_or(JsValue::NULL, JsValue::from_obj))),
        Opened::Host(url) => {
            let mark = cx.root_mark();
            let args = [cx.vm.new_string(&url), cx.vm.new_string(&target), cx.vm.new_string(&features_text)];
            for value in args { cx.root(value); }
            let result = crate::session::navigation::window_open(cx, t, &args);
            cx.root_reset(mark);
            result
        }
        Opened::Existing(frame, url) => {
            if let Some(url) = url {
                with_host(cx, |_, h| { h.frames.joint.pushing.insert(frame); Ok(()) })?;
                navigate_frame_to(cx, u64::from(frame.0.get()), &url.as_str(), "href", false)?;
            }
            // `_self`, `_parent` and `_top` keep their opener and ignore `noopener`, which hands
            // out no window, reused or new.
            let special = ["_self", "_parent", "_top"].iter().any(|k| target.eq_ignore_ascii_case(k));
            if hosted && features.noopener && !special { return Ok(JsValue::NULL); }
            with_host(cx, |vm, h| Ok({
                if source != Some(frame) && !special { h.frames.openers.insert(frame, source); }
                crate::frame_proxy::window_ref_for(vm, h, Some(frame), caller).map_or(JsValue::NULL, JsValue::from_obj)
            }))
        }
        Opened::Popup(opener, source_doc, url) => {
            // Under a page that isolates itself, a frame of another origin opens strangers.
            let stranger = with_host(cx, |_, h| Ok(opened_by_stranger(h, opener)))?;
            features.noopener |= stranger;
            open_popup(cx, opener, source_doc, if stranger { "_blank" } else { &target }, url, features)
        }
    }
}

fn opened_by_stranger(h: &WebHost, opener: Option<NodeId>) -> bool {
    let top = crate::frame_proxy::top_context_of(h, opener);
    window_policy(h, top).0 == CrossOriginOpenerPolicy::SameOrigin && !crate::frame_proxy::contexts_same_origin(h, opener, top)
}

/// The frame or window `name` finds from the window `source`: one in it first, then one in the
/// rest of its tree, then another window. One in another browsing context group is not found.
pub(crate) fn named_window(h: &WebHost, source: Option<NodeId>, name: &str) -> Option<NodeId> {
    let top = |ctx: Option<NodeId>| crate::frame_proxy::top_context_of(h, ctx);
    let within = |mut ctx: NodeId| loop {
        if Some(ctx) == source { return true; }
        match crate::frame_proxy::parent_context_of(h, Some(ctx)) {
            Some(parent) if parent != ctx => ctx = parent,
            _ => return source.is_none() && top(Some(ctx)).is_none(),
        }
    };
    // A window nobody has named goes by what its element says now.
    let called = |id: NodeId, own: &str| if own.is_empty() { h.page.dom.get_attr(id, "name") == Some(name) } else { own == name };
    h.frames.by_iframe.iter()
        .filter(|(&id, f)| f.active && called(id, &f.name) && h.is_in_active_doc(id)
            && !h.frames.popups.get(&id).is_some_and(Popup::is_closed) && h.context_group(Some(id)) == h.context_group(source))
        .map(|(&id, _)| id)
        .min_by_key(|&id| (if within(id) { 0 } else if top(Some(id)) == top(source) { 1 } else { 2 }, id.0.get()))
}

fn open_popup(cx: &mut JsContext<'_>, opener: Option<NodeId>, source_doc: NodeId, target: &str, url: Url, features: WindowFeatures) -> JsResult<JsValue> {
    let popup = with_host(cx, |vm, h| {
        let opener_doc = crate::frame_proxy::context_doc(h, opener).unwrap_or(h.page.doc);
        crate::dom_bindings::reserve(vm, h, 5)?;
        let node = h.page.dom.create_element(Namespace::Html, "iframe");
        h.own_detached(node, opener_doc);
        if !target.eq_ignore_ascii_case("_blank") { let _ = h.page.dom.set_attr(node, "name", target); }
        // A new window is what a user activation allows once.
        h.consume_user_activation();
        h.frames.popups.insert(node, Popup { opener, disowned: features.noopener, features, left: None,
            policy: if features.noopener { OpenerPolicy::default() } else { opener_policy(h, opener_doc) },
            no_referrer: features.noreferrer, closing: false, closed: false, history: WindowHistory::default() });
        Ok(node)
    })?;
    if crate::frames::ensure_frame_window(cx, popup)?.is_none() { return Ok(JsValue::NULL); }
    let (vm, h) = host_parts(cx)?;
    if url.scheme() == "about" && url.path() == "blank" {
        if let Some(frame) = h.frames.by_iframe.get_mut(&popup) {
            frame.url = url.clone();
            frame.window_reusable = false;
            h.documents.urls.insert(frame.doc, url);
        }
    } else {
        h.frames.joint.replacing.insert(popup);
        h.actions.push(HostAction::FrameNavigateUrl { iframe: popup, source: source_doc, url });
    }
    if features.noopener { return Ok(JsValue::NULL); }
    Ok(crate::frame_proxy::window_ref_for(vm, h, Some(popup), opener).map_or(JsValue::NULL, JsValue::from_obj))
}

/// A `noreferrer` window names no referrer for its first document.
pub(crate) fn drop_popup_referrer(h: &mut WebHost, frame: NodeId, job: &mut NavFetchJob) {
    let Some(popup) = h.frames.popups.get_mut(&frame).filter(|p| p.no_referrer) else { return };
    popup.no_referrer = false;
    job.referrer = None;
    job.referrer_policy = makepad_web_net::ReferrerPolicy::NoReferrer;
    if let Some(state) = h.frames.by_iframe.get_mut(&frame) {
        state.referrer_source = (None, job.referrer_policy);
    }
}

/// `close()` of any window: only one that `window.open` made closes. A hosted popup closes
/// here; the page's own window asks the browser, which closes the tab if a page opened it,
/// when the caller may navigate the top (a sandboxed frame may not).
pub(crate) fn window_close(cx: &mut JsContext<'_>, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let window = crate::window_attributes::receiver(cx, t, false)?;
    let (vm, h) = host_parts(cx)?;
    match h.frames.by_window.get(&window) {
        Some(&popup) => close_popup(h, popup),
        None => if crate::frame_proxy::may_navigate(h, crate::frame_proxy::caller_context(vm, h), None, None) {
            crate::session::navigation::close_own_window(h);
        },
    }
    Ok(JsValue::UNDEFINED)
}

fn close_popup(h: &mut WebHost, popup: NodeId) {
    let Some(state) = h.frames.popups.get_mut(&popup).filter(|p| !p.closing) else { return };
    state.closing = true;
    // The navigation of a closing window is its discard ([`PageSession::discard_closing_popup`]).
    h.actions.push(HostAction::FrameNavigateUrl { iframe: popup, source: h.owner_document(popup), url: about_blank() });
}

/// The `WindowProxy` of the window that opened `ctx`, as `caller` sees it.
pub(crate) fn opener_of(vm: &mut Vm, h: &mut WebHost, ctx: Option<NodeId>, caller: Option<NodeId>) -> JsValue {
    if ctx.is_none() {
        return h.frames.popup_proxies.get(&0).filter(|p| !p.closed)
            .map_or(JsValue::NULL, |p| JsValue::from_obj(p.object));
    }
    let Some(frame) = ctx.filter(|c| h.frames.by_iframe.get(c).is_some_and(|f| f.active)) else { return JsValue::NULL };
    let popup = h.frames.popups.get(&frame);
    if popup.is_some_and(|p| p.closed) { return JsValue::NULL; }
    let named = h.frames.openers.get(&frame).copied();
    let Some(opener) = named.or_else(|| popup.filter(|p| !p.disowned).map(|p| p.opener)) else { return JsValue::NULL };
    // An opener that is gone is none.
    if opener.is_some_and(|o| !h.is_in_active_doc(o) || h.frames.popups.get(&o).is_some_and(|p| p.closed)) { return JsValue::NULL; }
    crate::frame_proxy::window_ref_for(vm, h, opener, caller).map_or(JsValue::NULL, JsValue::from_obj)
}

/// `window.opener`: assigning `null` disowns the opener, anything else replaces the property.
pub(crate) fn install_opener(vm: &mut Vm, window: ObjId) {
    crate::js_host::accessor(vm, window, "opener",
        Some(|cx, t, _| {
            let window = crate::window_attributes::receiver(cx, t, false)?;
            let (vm, h) = host_parts(cx)?;
            let ctx = h.frames.by_window.get(&window).copied();
            let caller = crate::frame_proxy::caller_context(vm, h);
            Ok(opener_of(vm, h, ctx, caller))
        }),
        Some(|cx, t, a| {
            let value = crate::js_host::arg(a, 0);
            let (vm, h) = host_parts(cx)?;
            let (ctx, window) = crate::frame_proxy::require_same_origin_window(vm, h, t)?;
            if value.is_null() {
                let Some(frame) = ctx else {
                    h.frames.popup_proxies.remove(&0);
                    return Ok(JsValue::UNDEFINED)
                };
                h.frames.openers.remove(&frame);
                if let Some(popup) = h.frames.popups.get_mut(&frame) { popup.disowned = true; }
            } else {
                let key = vm.atoms.intern("opener");
                if !vm.delete_own(window, key) { return Err(vm.type_error("Cannot redefine property: opener")); }
                vm.define_value(window, key, value, PropFlags::DEFAULT);
            }
            Ok(JsValue::UNDEFINED)
        }));
}

/// Whether the browsing context that showed `window` is gone.
fn window_gone(cx: &mut JsContext<'_>, window: JsValue) -> JsResult<bool> {
    with_host(cx, |vm, h| Ok(match crate::frame_proxy::resolve_window_ctx(vm, h, window) {
        Some(Some(frame)) => !h.is_in_active_doc(frame) || !h.frames.by_iframe.get(&frame).is_some_and(|f| f.active),
        Some(None) => false,
        None => true,
    }))
}

/// `closed` of a `window.open` window: true from the `close()` call, before the discard.
pub(crate) fn install_closed(vm: &mut Vm, window: ObjId) {
    crate::js_host::accessor(vm, window, "closed", Some(|cx, t, _| with_host(cx, |vm, h| {
        let Some(Some(frame)) = crate::frame_proxy::resolve_window_ctx(vm, h, t) else { return Ok(JsValue::FALSE) };
        let closed = h.frames.popups.get(&frame).is_none_or(Popup::is_closed)
            || !h.frames.by_iframe.get(&frame).is_some_and(|f| f.active);
        Ok(JsValue::from_bool(closed))
    })), None);
}

/// The URL of a `<meta http-equiv="refresh">` that redirects at once: `0`,
/// optionally followed by `;url=...`. A delay, another scheme or the page's own
/// address gives `None`.
pub(crate) fn refresh_target(content: &str, base: &Url, current: &Url, is_file: bool) -> Option<Url> {
    let content = content.trim_start();
    let digits = content.find(|c: char| !c.is_ascii_digit()).unwrap_or(content.len());
    if digits == 0 || content[..digits].trim_start_matches('0') != "" { return None; }
    let rest = content[digits..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    // The delay ends the content or is followed by whitespace, `;` or `,`.
    if !rest.is_empty() && !rest.starts_with(|c: char| c.is_ascii_whitespace() || c == ';' || c == ',') { return None; }
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let rest = rest.strip_prefix([';', ',']).unwrap_or(rest).trim_start_matches(|c: char| c.is_ascii_whitespace());
    // `url` is a keyword only when `=` follows it.
    let rest = match rest.get(..3).filter(|u| u.eq_ignore_ascii_case("url")) {
        Some(_) => rest[3..].trim_start_matches(|c: char| c.is_ascii_whitespace()).strip_prefix('=')
            .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_whitespace())),
        None => rest,
    };
    let target = match rest.chars().next() {
        Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
        _ => rest.trim_end(),
    };
    if target.is_empty() { return None; }
    let url = Url::parse_with_base(target, base).ok()?;
    let allowed = matches!(url.scheme(), "http" | "https") || (url.scheme() == "file" && is_file);
    (allowed && !url.eq_excluding_fragment(current)).then_some(url)
}

/// Follows a frame document's `Refresh` header or `<meta http-equiv=refresh>` that redirects
/// at once.
pub(crate) fn follow_frame_refresh(h: &mut WebHost, iframe: NodeId) {
    let header = h.frames.refresh_headers.remove(&iframe);
    let Some(frame) = h.frames.by_iframe.get(&iframe).filter(|f| f.active) else { return };
    let (doc, url) = (frame.doc, frame.url.clone());
    // A sandbox without `allow-scripts` also turns automatic navigation off.
    if !h.scripts_allowed(doc) { return; }
    let base = h.document_base(doc);
    let files = h.opens_local_files(doc);
    let Some(target) = header.and_then(|c| refresh_target(&c, &url, &url, files)).or_else(|| h.page.dom.descendants(doc).find_map(|node| {
        let e = h.page.dom.element_data(node)?;
        let refresh = e.is_html("meta") && e.attr("http-equiv").is_some_and(|a| a.trim().eq_ignore_ascii_case("refresh"));
        refresh.then(|| e.attr("content")).flatten()
            .and_then(|c| refresh_target(c, &base, &url, files))
    })) else { return };
    h.frames.joint.replacing.insert(iframe);
    h.actions.push(HostAction::FrameNavigateUrl { iframe, source: doc, url: target });
}
