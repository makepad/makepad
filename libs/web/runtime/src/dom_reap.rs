//! Frees detached DOM subtrees that nothing can reach any more. A turn whose
//! reap inputs match the last reap that freed nothing skips in O(1).
#![forbid(unsafe_code)]
use super::{HostAction, WebHost, WrapperKind, ANCESTOR_WALK_DEPTH};
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_css::FastSet;
use makepad_web_dom::{Dom, NodeId};

/// What a reap reads, in counters and sizes. Every input either bumps the DOM
/// generation, changes one of these sizes, bumps `finalized_host_seq` (a
/// wrapper, range, traversal, collection or event went away), bumps
/// `reap_epoch` (resize delivery or an in-place range or owner edit) or moves the selected
/// range's ends. Pins that clear without any of those (parser, scripts, events
/// mid-dispatch, media outside the main document) block the cache.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReapState {
    dom_generation: u64,
    finalized_host_seq: u64,
    reap_epoch: u64,
    traversal_stamp: u64,
    detached_roots_len: usize,
    ranges_len: usize,
    traversals_len: usize,
    collections_len: usize,
    attrs_len: usize,
    template_docs_len: usize,
    owners_len: usize,
    frames_len: usize,
    selected_range_nodes: Option<(u64, NodeId, NodeId)>,
}

impl ReapState {
    fn capture(h: &WebHost) -> Self {
        Self {
            dom_generation: h.page.dom.generation(),
            finalized_host_seq: h.finalized_host_seq,
            reap_epoch: h.reap_epoch,
            traversal_stamp: traversal_stamp(h),
            detached_roots_len: h.detached_roots.len(),
            ranges_len: h.ranges.len(),
            traversals_len: h.traversals.len(),
            collections_len: h.collections.len(),
            attrs_len: h.attrs.nodes.len(),
            template_docs_len: h.documents.template_docs.len(),
            owners_len: h.documents.owners.len(),
            frames_len: h.frames.by_iframe.len(),
            selected_range_nodes: h.selected_range.and_then(|(id, _)| h.ranges.get(&id).map(|r| (id, r.start.node, r.end.node))),
        }
    }
}

fn splitmix64(x: u64) -> u64 {
    let x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// An order-independent hash of every traversal's nodes, so a TreeWalker or
/// NodeIterator that moves in place changes the state. 0 with none.
fn traversal_stamp(h: &WebHost) -> u64 {
    h.traversals.iter().fold(0, |stamp, (&id, w)| {
        let one = w.nodes().enumerate().fold(splitmix64(id), |acc, (i, n)| {
            splitmix64(acc ^ u64::from(n.0.get()) ^ ((i as u64) << 32))
        });
        stamp.wrapping_add(one)
    })
}

/// The root reached through parents, shadow hosts and template hosts.
pub(crate) fn arena_root(dom: &Dom, n: NodeId) -> NodeId {
    dom.host_including_root(n)
}

pub(crate) fn component(dom: &Dom, root: NodeId) -> Vec<NodeId> {
    let mut nodes = vec![root];
    let mut i = 0;
    while i < nodes.len() {
        let n = nodes[i];
        nodes.extend(dom.children(n));
        nodes.extend(dom.template_content(n));
        nodes.extend(dom.shadow_root(n));
        i += 1;
    }
    nodes
}

impl WebHost {
    /// Records an in-place edit the reap reads that leaves the DOM generation alone.
    #[inline]
    pub(crate) fn bump_reap_epoch(&mut self) {
        self.reap_epoch = self.reap_epoch.wrapping_add(1);
    }

    /// The roots work in flight keeps alive, for the GC mark. `mark_host_roots`
    /// refreshed the in-document marks under this same condition.
    pub(crate) fn pinned_roots(&self) -> FastSet<NodeId> {
        let wrapped = self.node_wrappers.len().saturating_add(self.shadow.shadow_adopted.len());
        self.pinned_roots_with_cache(wrapped.saturating_mul(ANCESTOR_WALK_DEPTH) >= self.page.dom.node_count())
    }

    /// With `in_doc_fast`, a node in the main document pins it through the
    /// current in-document marks instead of an ancestor walk.
    fn pinned_roots_with_cache(&self, in_doc_fast: bool) -> FastSet<NodeId> {
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let mut roots = FastSet::default();
        let mut pin = |n| {
            roots.insert(if in_doc_fast && dom.is_in_document(doc, n) { doc } else { arena_root(dom, n) });
        };
        if let Some(parser) = &self.page.parser { parser.visit_retained_nodes(&mut pin); }
        for step in self.documents.xml_steps.values().flatten() {
            use crate::documents::XmlStep;
            match *step {
                XmlStep::Insert(parent, node) => { pin(parent); pin(node); }
                XmlStep::Run(script) => pin(script),
            }
        }
        if let Some(crate::page::StyleBlocked::Inline((n, _))) = &self.page.style_blocked { pin(*n); }
        for n in self.current_script.iter().map(|&(_, s)| s).chain(self.inline_scripts.iter().copied()).chain(self.pinned_nodes.iter().copied()).chain(self.page.blocking_script.iter().copied())
            .chain(self.page.written_scripts.iter().chain(self.documents.written_deferred.values().flatten()).map(|script| script.node))
            .chain(self.page.dom_tasks.iter().filter_map(|task| task.node())).chain(self.page.async_scripts.values().copied())
            .chain(self.page.defer_queue.iter().chain(&self.page.ordered_scripts).map(|item| *item.node())) { pin(n); }
        self.modules.pin_nodes(&mut pin);
        self.shadow.pin_nodes(&mut pin);
        self.custom_elements.pin_nodes(&mut pin);
        self.frames.pin_roots(&mut pin);
        self.media.pin_nodes(&mut pin); self.media_playback.pin_nodes(&mut pin);
        for ev in self.live_events.values() {
            for step in ev.path() { pin(step.node); pin(step.target); }
        }
        for action in &self.actions {
            match action {
                HostAction::RunDynamicScript(script) | HostAction::WrittenFrameScript { script, .. } => pin(script.node),
                HostAction::FrameNavigate(iframe) => pin(*iframe),
                HostAction::FrameDocumentClosed { doc, .. } => pin(*doc),
                HostAction::FrameNavigateUrl { iframe, source, .. } => { pin(*iframe); pin(*source); }
                _ => {}
            }
        }
        roots
    }

    /// True while a pin source in [`Self::pinned_roots`] is active that can
    /// clear without a change [`ReapState`] sees; a no-op reap then is not cached.
    fn has_transient_reap_pins(&self) -> bool {
        let page = &self.page;
        if page.parser.is_some() || page.style_blocked.is_some() || self.current_script.is_some() || !self.inline_scripts.is_empty()
            || !self.pinned_nodes.is_empty() || page.blocking_script.is_some() || !page.written_scripts.is_empty()
            || !page.dom_tasks.is_empty() || !page.async_scripts.is_empty() || !page.defer_queue.is_empty()
            || !page.ordered_scripts.is_empty() || !self.documents.written_deferred.is_empty() || !self.actions.is_empty() || self.event_dispatch_depth != 0
            || self.modules.has_script_loads()
            || self.frames.by_iframe.values().any(|f| f.counting_load || f.parser.is_some() || f.blocking_script.is_some()
                || !f.defer_scripts.is_empty() || !f.async_scripts.is_empty() || f.modules.has_script_loads())
            || self.live_events.values().any(|ev| !ev.path().is_empty()) {
            return true;
        }
        // A pin in the main document pins only `doc`, which is never reaped;
        // it leaving the document bumps the DOM generation.
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let mut any = false;
        let mut emit = |n: NodeId| if !dom.is_in_document(doc, n) { any = true; };
        self.shadow.pin_nodes(&mut emit);
        self.custom_elements.pin_nodes(&mut emit);
        self.media.pin_nodes(&mut emit);
        self.media_playback.pin_nodes(&mut emit);
        any
    }

    /// Every root the reap must keep: [`Self::pinned_roots_with_cache`] plus live
    /// ranges, traversals and collections, their owner documents, template
    /// documents and attribute owners. `in_doc_fast` needs current in-document marks.
    fn reap_pins(&self, in_doc_fast: bool) -> FastSet<NodeId> {
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let mut pins = self.pinned_roots_with_cache(in_doc_fast);
        // Without an explicit owner on a node in `doc`, a node in `doc` is owned
        // by `doc` or its template document, which the loop below pins.
        let doc_has_foreign_owners = in_doc_fast && !self.documents.owners.is_empty()
            && self.documents.owners.keys().any(|&k| dom.is_in_document(doc, k));
        for n in self.ranges.values().flat_map(|r|[r.start.node,r.end.node])
            .chain(self.traversals.values().flat_map(|w|w.nodes()))
            .chain(self.collections.values().map(|c| c.root)){
            if in_doc_fast && dom.is_in_document(doc, n) {
                pins.insert(doc);
                if doc_has_foreign_owners || self.attrs.nodes.contains_key(&n) { pins.insert(self.owner_document(n)); }
            } else {
                pins.insert(arena_root(dom,n));
                pins.insert(self.owner_document(n));
            }
        }
        // A detached node can keep a foreign document alive before JS has
        // ever requested its ownerDocument wrapper.
        for &root in &self.detached_roots {
            if dom.node(root).is_some() && dom.parent(root).is_none() {
                let owner = self.owner_document(root);
                if owner != root { pins.insert(owner); }
            }
        }
        // Preserve the lazily allocated document while its owner is alive.
        for (&owner,&tdoc) in &self.documents.template_docs {
            if owner!=tdoc && (owner==doc || self.wrapper(owner, WrapperKind::Node).is_some() || pins.contains(&owner)){pins.insert(tdoc);}
        }
        for (&n,attr) in &self.attrs.nodes {
            if self.wrapper(n, WrapperKind::Node).is_some() || pins.contains(&n) {
                if let Some(el)=attr.element {
                    pins.insert(if in_doc_fast && dom.is_in_document(doc, el) { doc } else { arena_root(dom,el) });
                }
            }
        }
        pins
    }

    pub fn reap_detached_dom(&mut self) {
        if self.event_dispatch_depth != 0 { return; }
        self.reap_detached_dom_force();
    }

    pub fn reap_detached_dom_force(&mut self) {
        if self.detached_roots.is_empty() { return; }
        let state = ReapState::capture(self);
        // A cached state was taken with no pending records, and records come
        // only with DOM mutations, which bump the generation.
        if self.last_noop_reap == Some(state) { return; }
        // A pending record, namespaced attribute records included, may be the
        // only reference to a detached target until delivery wraps it.
        if !self.observers.is_empty() && (self.page.dom.has_pending_mutations()
            || self.observers.values().any(|o| !o.extra_records.is_empty())) {
            self.last_noop_reap = None;
            return;
        }
        self.reap_full_walks = self.reap_full_walks.wrapping_add(1);
        let doc = self.page.doc;
        // Use the GC's crossover between walking the document and walking
        // ancestors. A delivered event with a cleared path pins no nodes.
        let paths = self.collections.len() + self.ranges.len() * 2 + self.traversals.len()
            + self.pinned_nodes.len();
        let in_doc_fast = paths.saturating_mul(ANCESTOR_WALK_DEPTH) >= self.page.dom.node_count();
        if in_doc_fast { self.page.dom.refresh_in_document_cache(doc); }
        let pins = self.reap_pins(in_doc_fast);
        // A detached target is weak once the observer has reported the loss of its box.
        let observed: FastSet<NodeId> = self.resize_observers.values()
            .flat_map(|o| o.targets.iter().copied().filter(move |&n| o.awaits_zero(n))).collect();
        let dom = &mut self.page.dom;
        let mut freed = FastSet::default();
        let wrapped = &self.node_wrappers;
        self.detached_roots.retain(|&n| {
            if dom.node(n).is_none() || arena_root(dom, n) != n { return false; }
            if pins.contains(&n) || wrapped.contains_key(&n) || observed.contains(&n) { return true; }
            let nodes = component(dom,n);
            if nodes[1..].iter().any(|n| wrapped.contains_key(n) || observed.contains(n)) { return true; }
            freed.extend(nodes);
            dom.free_subtree(n);
            false
        });
        if self.detached_roots.capacity() > 2 * self.detached_roots.len() {
            self.detached_roots.shrink_to_fit();
        }
        if freed.is_empty() {
            // Captured after the pass: it may have dropped attached or freed
            // roots from `detached_roots`.
            self.last_noop_reap = if self.has_transient_reap_pins() { None } else { Some(ReapState::capture(self)) };
            return;
        }
        self.last_noop_reap = None;
        self.nodes_after_reap = self.nodes_after_reap.min(self.page.dom.node_count());
        self.documents.prune(&freed);
        self.frames.prune(&freed);
        self.events.forget_frames(&mut self.page.dom, &freed);
        self.media.prune(&freed); self.media_playback.prune(&freed, &mut self.events_out, &mut self.page.pictures.videos);
        self.events.detached_frame_docs.retain(|n| !freed.contains(n));
        self.permissions.forget_docs(|doc| freed.contains(&doc));
        self.cookie_watch.forget_docs(|doc| freed.contains(&doc));
        self.preloads.prune(&|link| freed.contains(link));
        self.attrs.prune(&freed);
        self.stable_refs.get_mut().forget_nodes(&freed);
        self.page.pictures.placeholder_sizes.retain(|n, _| !freed.contains(n));
        for &node in &freed { crate::gpu_bridge::release(self, node); }
        let canvases: Vec<NodeId> = self.canvases.keys().copied().filter(|n| freed.contains(n)).collect();
        for node in &canvases {
            if let Some(surface) = self.canvases.remove(node) {
                self.canvas_bytes -= surface.byte_len();
                self.page.pictures.canvases.remove(node);
                self.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle: surface.handle }));
            }
        }
        for obs in self.intersection_observers.values_mut() { obs.prune(&freed); }
        for obs in self.resize_observers.values_mut() { obs.prune(&freed); }
        let trees: Vec<NodeId> = self.shadow.linked_specs.keys().copied().filter(|root| freed.contains(root)).collect();
        self.page.sheet_url_referrers.drop_trees(trees.iter());
        self.shadow.prune_nodes(&freed);
        self.custom_elements.prune_nodes(&freed);
        self.animations.prune_nodes(&freed);
        for frame in self.frames.by_iframe.values_mut() {
            frame.render.animations.prune_nodes(&freed);
            frame.render.styles.forget(&freed);
            frame.render.base_styles.forget(&freed);
        }
        self.web_anim.prune_nodes(&freed);
        self.page.non_force_async.retain(|n| !freed.contains(n));
        self.input.forget(&freed);
        for obs in self.observers.values_mut() { obs.configs.retain(|n, _| !freed.contains(n)); }
        self.owners.retain(|_,n| !freed.contains(n));
        self.pseudo_boxes.retain(|n, _| !freed.contains(n));
        self.form_names.retain(|n, _| !freed.contains(n));
        self.dirty.detached_owners.retain(|n| !freed.contains(n));
        self.styles.forget(&freed);
        self.base_styles.forget(&freed);
        // The arena compacted its tail: hand the style maps' dead tail slots back once they
        // hold over twice the arena (a large subtree left), not on every small reap.
        let slots = self.page.dom.slot_count();
        for styles in [&mut self.styles, &mut self.base_styles] {
            if styles.elements.capacity() > 2 * slots { styles.shrink_to_fit(); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{arena_root, component, ReapState};
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_dom::NodeId;
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
    use std::num::NonZeroU32;

    fn load(html: &str) -> PageSession {
        let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        page
    }

    fn js(page: &mut PageSession, source: &str) -> String {
        let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        let (ok, value) = events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
            _ => None,
        }).expect("script evaluation result");
        assert!(ok, "{source}: {value}");
        value
    }

    /// The live node whose `id` attribute is `id`, in or out of a document.
    fn by_id(page: &PageSession, id: &str) -> NodeId {
        let dom = &page.host.page.dom;
        (1..dom.slot_count() as u32).filter_map(NonZeroU32::new).map(NodeId)
            .find(|&n| dom.node(n).is_some() && dom.get_attr(n, "id") == Some(id))
            .unwrap_or_else(|| panic!("a live node with id {id}"))
    }

    fn alive(page: &PageSession, nodes: &[NodeId]) -> bool {
        nodes.iter().all(|&n| page.host.page.dom.node(n).is_some())
    }

    fn freed(page: &PageSession, nodes: &[NodeId]) -> bool {
        nodes.iter().all(|&n| page.host.page.dom.node(n).is_none())
    }

    /// Turns with no new work, each ending in the reap `after_turn` runs.
    fn idle_turns(page: &mut PageSession, turns: usize) {
        for _ in 0..turns {
            page.tick(false, &mut FixedTextMeasurer);
            page.host.reap_detached_dom();
        }
    }

    fn settle(page: &mut PageSession) {
        page.collect_garbage();
        idle_turns(page, 2);
    }

    #[test]
    fn the_window_handlers_of_a_frame_without_script_go_with_it() {
        let mut page = load("<!doctype html><iframe srcdoc='<body onresize=go()>'></iframe>");
        let frames: Vec<NodeId> = page.host.events.frame_windows.keys().copied().collect();
        assert_eq!(frames.len(), 1);
        js(&mut page, "document.querySelector('iframe').remove()");
        settle(&mut page);
        assert!(freed(&page, &frames) && page.host.events.frame_windows.is_empty());
    }

    #[test]
    fn web_host_gc_consolidated_wrappers_and_class_o1() {
        use crate::js_host::{WrapperKind, CLASSES};
        let mut page = load("<!doctype html><body hidden><a></a><div id=live></div><div id=dead></div><table></table>");
        page.js.as_mut().unwrap().with_context(None, |cx| {
            for &(class, name) in CLASSES {
                let id = page.host.class_id(class);
                assert!(page.host.host_class(id) == Some(class));
                assert_eq!(cx.vm.host_classes[id.0 as usize].name, name);
            }
            Ok(())
        }).unwrap();
        assert!(page.host.host_class(makepad_js::HostClassId(u32::MAX)).is_none());
        js(&mut page, r#"
            const link = document.querySelector('a'), tokens = link.classList;
            link.relList;
            const rows = document.querySelector('table').rows;
            (() => {
                for (const id of ['live', 'dead'])
                    document.getElementById(id).innerHTML = '<i></i>'.repeat(1000);
                const nodes = document.querySelectorAll('i');
                for (let i = 0; i < nodes.length; i++) {
                    const n = nodes[i];
                    if (i % 5 === 0) { n.style; n.classList; n.dataset; n.children; n.childNodes; n.attributes; n.getElementsByTagName('b'); }
                }
            })(); 0
        "#);
        let live = component(&page.host.page.dom, by_id(&page, "live"));
        let dead = component(&page.host.page.dom, by_id(&page, "dead"));
        assert_eq!((live.len(), dead.len()), (1001, 1001));
        let before: Vec<_> = live.iter().map(|n| page.host.node_wrappers[n].objects).collect();
        assert!(dead.iter().all(|n| page.host.node_wrappers.contains_key(n)));
        for &n in live[1..].iter().step_by(5) {
            for kind in [WrapperKind::Style, WrapperKind::ClassList, WrapperKind::Dataset,
                WrapperKind::Children, WrapperKind::ChildNodes, WrapperKind::Attributes] {
                assert!(page.host.wrapper(n, kind).is_some());
            }
        }
        js(&mut page, "document.getElementById('dead').remove(); 0");
        page.collect_garbage();
        assert!(freed(&page, &dead) && dead.iter().all(|n| !page.host.node_wrappers.contains_key(n)));
        assert!(alive(&page, &live));
        for (n, objects) in live.iter().zip(before) {
            assert_eq!(page.host.node_wrappers[n].objects, objects);
        }
        assert_eq!(js(&mut page, "link.classList === tokens && document.querySelector('table').rows === rows"), "true");
    }

    #[test]
    fn gc_keeps_node_resources_across_detach_and_reattachment() {
        let mut page = load("<!doctype html><body hidden><div id=branch><canvas></canvas><i></i></div>");
        js(&mut page, r#"
            var held, calls = 0;
            function checkBranch(branch) {
                branch.lastChild.dispatchEvent(new Event('tick'));
                return [calls, branch.firstChild.getContext('2d').fillStyle.stamp,
                    branch.shadowRoot.adoptedStyleSheets[0].stamp].join();
            }
            (() => {
                const branch = document.getElementById('branch');
                branch.lastChild.addEventListener('tick', () => calls++);
                const ctx = branch.firstChild.getContext('2d');
                ctx.fillStyle = ctx.createLinearGradient(0, 0, 1, 0);
                ctx.fillStyle.stamp = 23;
                const sheet = new CSSStyleSheet();
                sheet.stamp = 42;
                branch.attachShadow({mode:'open'}).adoptedStyleSheets = [sheet];
            })(); 0
        "#);
        let nodes = component(&page.host.page.dom, by_id(&page, "branch"));
        settle(&mut page);
        assert_eq!(js(&mut page, "checkBranch(document.getElementById('branch'))"), "1,23,42");
        js(&mut page, "held = document.getElementById('branch').lastChild; held.parentNode.remove(); 0");
        settle(&mut page);
        assert_eq!(js(&mut page, "checkBranch(held.parentNode)"), "2,23,42");
        js(&mut page, "document.body.appendChild(held.parentNode); held = null; 0");
        settle(&mut page);
        assert_eq!(js(&mut page, "checkBranch(document.getElementById('branch'))"), "3,23,42");
        js(&mut page, "document.getElementById('branch').remove(); 0");
        settle(&mut page);
        assert!(freed(&page, &nodes));
    }

    #[test]
    fn reap_detached_dom_skips_in_o1_on_repeated_turns_with_live_detached_node_and_many_collections() {
        let mut page = load("<!doctype html><body></body>");
        js(&mut page, "document.body.innerHTML = '<div><i></i></div>'.repeat(500);
            window.__cols = Array.from(document.querySelectorAll('div'), d => d.children);
            window.__detached = document.createElement('div'); __detached.id = 'gone';
            __detached.appendChild(document.createElement('span')); 0");
        settle(&mut page);
        assert!(page.host.collections.len() >= 500, "500 live collections, got {}", page.host.collections.len());
        let gone = by_id(&page, "gone");
        let subtree = component(&page.host.page.dom, gone);
        assert!(page.host.last_noop_reap.is_some(), "a settled reap that freed nothing is cached");
        let walks = page.host.reap_full_walks;
        idle_turns(&mut page, 120);
        assert_eq!(page.host.reap_full_walks, walks, "idle turns skip the pin pass");
        assert!(page.host.detached_roots.contains(&gone), "the held node stays a detached root");
        assert!(alive(&page, &subtree), "the held detached subtree stays alive");

        js(&mut page, "document.querySelector('div').title = 't'; 0");
        idle_turns(&mut page, 1);
        let after_change = page.host.reap_full_walks;
        assert!(after_change > walks, "a DOM change runs the pin pass again");
        idle_turns(&mut page, 120);
        assert_eq!(page.host.reap_full_walks, after_change, "the pass is cached again after the change");
        assert!(alive(&page, &subtree), "the held detached subtree survives the change");

        // Each mousemove allocates a live event whose dispatch path clears
        // before the turn's reap, so settled hover turns stay cached too.
        js(&mut page, "document.body.style.minHeight = '200px'; window.__moves = 0;
            document.addEventListener('mousemove', () => __moves++); 0");
        let hover = |page: &mut PageSession, turns: usize| for i in 0..turns {
            let x = 10. + (i % 2) as f32;
            page.handle_command(PageCommand::Input(WebInputEvent::MouseMove { x, y: 10. }), &mut FixedTextMeasurer);
            idle_turns(page, 1);
        };
        hover(&mut page, 4);
        let settled = page.host.reap_full_walks;
        hover(&mut page, 60);
        assert_eq!(page.host.reap_full_walks, settled, "settled mousemove turns skip the pin pass");
        assert_eq!(js(&mut page, "__moves"), "64", "every mousemove reached the listener");
        assert!(alive(&page, &subtree), "the held detached subtree survives hover");
    }

    #[test]
    fn unobserved_move_before_does_not_pin_detached_nodes() {
        let mut page = load("<!doctype html><main><i></i><b></b></main><p id=gone>x</p>");
        let gone = by_id(&page, "gone");
        js(&mut page, "const m = document.querySelector('main');
            m.moveBefore(m.lastChild, m.firstChild);
            document.getElementById('gone').remove(); 0");
        settle(&mut page);
        assert!(freed(&page, &[gone]));
        assert_eq!(js(&mut page, "m.firstChild.tagName"), "B");
    }

    #[test]
    fn new_wrappers_preserve_a_noop_reap_until_a_pin_is_released() {
        let mut page = load("<!doctype html><body><main id=a></main><main id=b></main></body>");
        js(&mut page, "window.held=document.createElement('article');held.id='old';held.innerHTML='<i id=child></i>';0");
        settle(&mut page);
        let root = by_id(&page, "old");
        let nodes = component(&page.host.page.dom, root);
        let walks = page.host.reap_full_walks;
        js(&mut page, "window.pins=[document.getElementById('a'),document.getElementById('b').style,held.firstChild];0");
        assert_eq!(walks, page.host.reap_full_walks);
        assert!(alive(&page, &nodes));
        js(&mut page, "held=null;0");
        settle(&mut page);
        assert!(alive(&page, &nodes), "a descendant wrapper keeps the component alive");
        js(&mut page, "pins=null;0");
        settle(&mut page);
        assert!(freed(&page, &nodes));
    }

    #[test]
    fn reap_detached_dom_still_frees_detached_subtree_after_gc_or_range_retarget() {
        let mut page = load("<!doctype html><body><p>x</p></body>");
        // Released by script: the next GC frees it although no-op reaps were cached.
        js(&mut page, "window.__tmp = document.createElement('section'); __tmp.id = 'tmpA';
            __tmp.innerHTML = '<p><b>x</b></p>'; 0");
        settle(&mut page);
        let a = by_id(&page, "tmpA");
        let subtree_a = component(&page.host.page.dom, a);
        assert_eq!(subtree_a.len(), 4, "section, p, b and text");
        let walks = page.host.reap_full_walks;
        idle_turns(&mut page, 10);
        assert_eq!(page.host.reap_full_walks, walks, "held subtree: idle reaps are cached");
        assert!(alive(&page, &subtree_a), "held subtree stays alive");
        js(&mut page, "window.__tmp = null; 0");
        page.collect_garbage();
        assert!(freed(&page, &subtree_a), "a released subtree is freed by the next GC");

        // Kept only by a live Range; moving the range in place changes no DOM
        // generation, size or finalization, only the reap epoch.
        js(&mut page, "window.__body = document.body; (function () {
            const d = document.createElement('article'); d.id = 'tmpB'; d.innerHTML = '<i>y</i>';
            window.__r = document.createRange(); __r.selectNodeContents(d); })(); 0");
        settle(&mut page);
        let b = by_id(&page, "tmpB");
        let subtree_b = component(&page.host.page.dom, b);
        assert!(alive(&page, &subtree_b), "a live range keeps its detached subtree across GC");
        let walks = page.host.reap_full_walks;
        idle_turns(&mut page, 10);
        assert_eq!(page.host.reap_full_walks, walks, "range-held subtree: idle reaps are cached");
        let before = ReapState::capture(&page.host);
        js(&mut page, "__r.setStart(document.body, 0); __r.collapse(true); 0");
        let after = ReapState::capture(&page.host);
        assert!(after.reap_epoch != before.reap_epoch, "the in-place retarget bumps the reap epoch");
        assert!(ReapState { reap_epoch: before.reap_epoch, ..after } == before, "only the epoch shows the retarget");
        idle_turns(&mut page, 1);
        assert!(page.host.reap_full_walks > walks, "the retarget invalidates the cached no-op reap");
        // The range's GC trace kept the subtree's wrappers; the next GC drops them and frees it.
        page.collect_garbage();
        assert!(freed(&page, &subtree_b), "the subtree is freed once the range points elsewhere");
    }

    #[test]
    fn wrapper_roots_keep_distinct_template_owners_attributes_and_mixed_observers() {
        let mut page = load("<!doctype html><body><template id=t><i></i></template><div id=live></div>");
        js(&mut page, r#"
            var seen = [], savedAttr;
            (() => {
                const foreign = document.implementation.createHTMLDocument();
                foreign.stamp = 42;
                foreign.adoptNode(t.content);
                t.content.firstChild.style.stamp = 7;
                const off = document.createElement('span');
                off.stamp = 11;
                off.setAttribute('title', 'test');
                savedAttr = off.getAttributeNode('title');
                const mixed = new MutationObserver(rs => seen.push(...rs.map(r => r.target.id || 'off')));
                for (const n of [live, off]) mixed.observe(n, { attributes:true });
            })(); 0
        "#);
        settle(&mut page);
        assert_eq!(js(&mut page, "[t.content.firstChild.ownerDocument.stamp,t.content.firstChild.style.stamp,savedAttr.ownerElement.stamp].join()"), "42,7,11");
        js(&mut page, "savedAttr.ownerElement.title='changed'; live.title='also'; 0");
        assert_eq!(js(&mut page, "seen.join()"), "off,live");
    }

    #[test]
    fn reap_detached_dom_preserves_pinned_template_and_foreign_document_subtrees() {
        let mut page = load("<!doctype html><body><template id=t><p id=tp>inert</p></template></body>");
        js(&mut page, "(function () {
            for (let i = 0; i < 20; i++) document.body.appendChild(document.createElement('div'));
            window.__cols = Array.from(document.querySelectorAll('div'), d => d.children);
            const t = document.getElementById('t');
            window.__tr = document.createRange(); __tr.selectNodeContents(t.content.firstChild);
            window.__clone = t.content.cloneNode(true); __clone.firstChild.id = 'clone';
            const f = document.implementation.createHTMLDocument('f');
            const fx = f.createElement('div'); fx.id = 'fx'; fx.innerHTML = '<span>q</span>';
            window.__fr = document.createRange(); __fr.selectNodeContents(fx);
            window.__fcol = fx.children;
            const ft = f.createElement('template'); ft.innerHTML = '<u id=fu>w</u>';
            document.body.appendChild(document.adoptNode(ft));
        })(); 0");
        settle(&mut page);
        let doc = page.host.page.doc;
        assert!(page.host.collections.len() >= 16, "enough live collections for the in-document fast path");
        let inert = page.host.documents.template_docs[&doc];
        let fx = by_id(&page, "fx");
        let fx_tree = component(&page.host.page.dom, fx);
        let foreign = page.host.owner_document(fx);
        assert!(foreign != doc && foreign != inert, "fx belongs to the foreign document");
        let foreign_tree = component(&page.host.page.dom, foreign);
        let clone_tree = component(&page.host.page.dom, arena_root(&page.host.page.dom, by_id(&page, "clone")));
        let fu = by_id(&page, "fu");
        let tp = by_id(&page, "tp");

        page.host.page.dom.refresh_in_document_cache(doc);
        assert!(page.host.reap_pins(true) == page.host.reap_pins(false), "the in-document fast path pins what the walks pin");
        let walks = page.host.reap_full_walks;
        idle_turns(&mut page, 20);
        assert_eq!(page.host.reap_full_walks, walks, "idle reaps are cached");
        page.host.last_noop_reap = None;
        page.host.reap_detached_dom_force();
        assert!(page.host.reap_full_walks > walks, "a cleared cache runs the full pass");
        for (what, nodes) in [("inert template document", &[inert][..]), ("foreign subtree", &fx_tree), ("foreign document", &foreign_tree),
            ("template clone", &clone_tree), ("adopted template content", &[fu]), ("template content", &[tp])] {
            assert!(alive(&page, nodes), "{what} stays alive while pinned");
        }

        js(&mut page, "window.__fr = null; window.__fcol = null; window.__clone = null; 0");
        page.collect_garbage();
        assert!(freed(&page, &fx_tree), "the foreign subtree is freed once unpinned");
        // A pass pins a detached root's owner before freeing the root; a pass
        // that freed something is not cached, so the next turn frees the owner.
        idle_turns(&mut page, 1);
        assert!(freed(&page, &foreign_tree), "the foreign document is freed once nothing owns into it");
        assert!(freed(&page, &clone_tree), "the released template clone is freed");
        assert!(alive(&page, &[inert, fu, tp]), "the main document's template document and contents stay");
        page.host.page.dom.refresh_in_document_cache(doc);
        assert!(page.host.reap_pins(true) == page.host.reap_pins(false), "fast and walked pins agree after the frees");
    }

    /// Every wrapper a script took keeps its tree alive until the script heap collects, which new
    /// nodes alone never ask for.
    #[test]
    fn one_script_may_drop_many_times_the_nodes_the_dom_may_hold() {
        let config = RuntimeConfig { max_dom_nodes: 3000, ..RuntimeConfig::default() };
        let mut page = PageSession::new(Size::new(400., 300.), config);
        let html = "<!doctype html><ul id=list></ul><div id=out></div>";
        page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
        js(&mut page, "var list = document.getElementById('list'), out = document.getElementById('out');
            var rows = '<li><b>1</b><i>2</i></li>'.repeat(100), touch = root => root.querySelectorAll('*').forEach(e => e.firstChild);
            customElements.define('x-row', class extends HTMLElement {}); 0");
        for way in [
            "list.innerHTML = rows; touch(list)",
            "out.innerHTML = '<ul></ul>'; out.firstChild.outerHTML = '<ol>' + rows + '</ol>'; touch(out)",
            "out.textContent = ''; out.insertAdjacentHTML('beforeend', rows); touch(out)",
            "touch(list.cloneNode(true))",
            "touch(document.importNode(list, true))",
            "touch(document.createRange().createContextualFragment(rows))",
            "touch(new DOMParser().parseFromString(rows, 'text/html'))",
            "for (let i = 0; i < 500; i++) new (customElements.get('x-row'))",
            "for (let i = 0; i < 500; i++) document.createElement('div').attachShadow({ mode: 'open' })",
            "for (let i = 0; i < 500; i++) { out.textContent = 'x'; out.firstChild.nodeName }",
            "for (let i = 0; i < 500; i++) { out.replaceChildren('a', 'b'); out.firstChild.nodeName }",
        ] {
            let source = format!("(() => {{ try {{ for (let r = 0; r < 40; r++) {{ {way} }} return 'ok'; }} catch (e) {{ return String(e); }} }})()");
            assert_eq!(js(&mut page, &source), "ok", "{way}");
        }
        assert_eq!(js(&mut page, "list.querySelectorAll('li').length"), "100", "what the document holds stays");
        // Nodes the page does hold still count.
        assert_eq!(js(&mut page, "window.held = []; try { for (let r = 0; r < 40; r++) held.push(list.cloneNode(true)); 'no limit' } catch (e) { String(e) }"),
            "RangeError: DOM node limit exceeded");
    }

    #[test]
    fn reap_detached_dom_microbench_120_turns() {
        let mut page = load("<!doctype html><body></body>");
        js(&mut page, "let p = document.body;
            for (let i = 0; i < 25; i++) { const w = document.createElement('section'); p.appendChild(w); p = w; }
            p.innerHTML = '<div><i></i></div>'.repeat(500);
            window.__cols = Array.from(document.querySelectorAll('div'), d => d.children);
            window.__detached = document.createElement('div'); 0");
        settle(&mut page);
        assert!(page.host.collections.len() >= 500);

        let t0 = std::time::Instant::now();
        for _ in 0..120 {
            let pins = page.host.reap_pins(false);
            std::hint::black_box(pins);
        }
        let walked_before = t0.elapsed();

        let t1 = std::time::Instant::now();
        for _ in 0..120 {
            page.host.last_noop_reap = None;
            page.host.reap_detached_dom_force();
        }
        let uncached_in_doc = t1.elapsed();

        let walks_before = page.host.reap_full_walks;
        let t2 = std::time::Instant::now();
        for _ in 0..120 {
            page.host.reap_detached_dom();
        }
        let cached_o1 = t2.elapsed();
        assert_eq!(page.host.reap_full_walks, walks_before);
        eprintln!(
            "REAP_MICROBENCH_120_TURNS walked_before_us={} uncached_in_doc_us={} cached_o1_us={}",
            walked_before.as_micros(),
            uncached_in_doc.as_micros(),
            cached_o1.as_micros()
        );
    }

    #[test]
    fn a_resize_observer_keeps_a_detached_target_until_its_zero_size_delivery() {
        let mut page = load("<!doctype html><body><div id=box style='width:30px;height:10px'></div><p id=p></p></body>");
        js(&mut page, "window.seen = []; window.ro = new ResizeObserver(list => { for (const e of list)
            seen.push(`${e.target.id}:${e.contentRect.width}`); }); ro.observe(document.getElementById('box')); 0");
        settle(&mut page);
        let target = by_id(&page, "box");
        assert_eq!(js(&mut page, "seen.splice(0).join()"), "box:30");
        // No script names the element any more; only the observer knows it.
        js(&mut page, "requestAnimationFrame(() => {}); document.getElementById('p').previousSibling.remove(); 0");
        settle(&mut page);
        assert!(alive(&page, &[target]) && page.host.resize_pending, "the zero size is pending");
        let walks = page.host.reap_full_walks;
        idle_turns(&mut page, 20);
        assert_eq!(page.host.reap_full_walks, walks, "waiting for the observer costs no walk");
        page.tick(true, &mut FixedTextMeasurer);
        assert_eq!(js(&mut page, "seen.splice(0).join()"), "box:0", "the target lost its box");
        settle(&mut page);
        assert!(freed(&page, &[target]), "no disconnect needed after the last delivery");
        assert!(page.host.resize_observers.values().next().unwrap().targets.is_empty());
        js(&mut page, "for (let i = 0; i < 20; i++) { const d = document.createElement('div'); d.id = 'new' + i; d.style.width = '50px'; p.append(d); } 0");
        settle(&mut page);
        assert_eq!(js(&mut page, "seen.join()"), "", "none of the new elements is observed");
    }

    #[test]
    fn a_resize_observer_stays_with_a_target_script_reattaches() {
        let mut page = load("<!doctype html><body><div style='width:30px;height:10px'></div></body>");
        js(&mut page, "window.seen = []; window.held = document.body.firstChild;
            new ResizeObserver(([e]) => seen.push(e.contentRect.width)).observe(held); 0");
        js(&mut page, "held.remove(); 0");
        settle(&mut page);
        js(&mut page, "document.body.append(held); 0");
        assert_eq!(js(&mut page, "seen.join()"), "30,0,30");
    }

    #[test]
    fn reusing_a_button_slot_does_not_reuse_its_accessibility_reference() {
        use makepad_web_types::{AiActionError, AiLocator, WebA11yFilter};
        let mut page = load("<!doctype html><body><button id=first></button><button id=kept></button></body>");
        let (first, kept) = (by_id(&page, "first"), by_id(&page, "kept"));
        let before = page.a11y_snapshot(&WebA11yFilter::default(), &mut FixedTextMeasurer);
        let old = page.host.lookup_ref(first).unwrap();
        let sibling = page.host.lookup_ref(kept).unwrap();
        js(&mut page, "document.body.firstChild.remove(); 0");
        settle(&mut page);
        assert!(freed(&page, &[first]) && page.host.lookup_ref(first).is_none());
        js(&mut page, "document.body.append(Object.assign(document.createElement('button'), {id: 'replacement'})); 0");
        assert_eq!(by_id(&page, "replacement"), first);
        page.a11y_snapshot(&WebA11yFilter::default(), &mut FixedTextMeasurer);
        assert_ne!(page.host.lookup_ref(first).unwrap(), old);
        assert_eq!(page.host.lookup_ref(kept), Some(sibling));
        let loc = AiLocator::Ref { ref_id: old, snapshot_id: Some(before.snapshot_id) };
        assert!(matches!(page.resolve_locator_target(&loc, true, &mut FixedTextMeasurer), Err(AiActionError::StaleElementRef { .. })));
    }

    #[test]
    fn freeing_a_form_costs_its_controls_not_the_document() {
        // The shortest of many runs: how long a busy machine takes says nothing.
        let shortest = |elements: usize| {
            let mut page = load(&format!("<!doctype html><body>{}<div id=out></div></body>", "<p><i></i></p>".repeat(elements / 2)));
            (0..40).map(|_| {
                js(&mut page, "out.innerHTML = '<form><input><input></form>'; out.textContent = ''; 0");
                page.collect_garbage();
                let (dom, doc) = (&mut page.host.page.dom, page.host.page.doc);
                let (form, input) = (dom.create_element(makepad_web_dom::Namespace::Html, "form"), dom.create_element(makepad_web_dom::Namespace::Html, "input"));
                let body = dom.children(dom.children(doc).last().unwrap()).last().unwrap();
                dom.append_child(body, input).unwrap();
                dom.set_form_owner(input, Some(form));
                page.host.detached_roots.insert(form);
                let start = std::time::Instant::now();
                page.host.reap_detached_dom_force();
                let took = start.elapsed();
                let dom = &mut page.host.page.dom;
                assert!(dom.node(form).is_none() && dom.element_data(input).unwrap().form.as_ref().unwrap().owner.is_none());
                dom.free_subtree(input);
                took
            }).min().unwrap()
        };
        let (small, large) = (shortest(200), shortest(40_000));
        assert!(large < small * 10 + std::time::Duration::from_micros(40), "200 elements: {small:?}, 40000: {large:?}");
    }
}
