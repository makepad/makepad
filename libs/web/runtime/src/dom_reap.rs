//! Frees detached DOM subtrees that nothing can reach any more. A turn whose
//! reap inputs match the last reap that freed nothing skips in O(1).
#![forbid(unsafe_code)]
use super::{HostAction, WebHost, ANCESTOR_WALK_DEPTH};
use crate::{ResourceOp, RuntimeEvent};
use makepad_web_dom::{Dom, NodeId};
use std::collections::HashSet;

/// What a reap reads, in counters and sizes. Every input either bumps the DOM
/// generation, changes one of these sizes, bumps `finalized_host_seq` (a
/// wrapper, range, traversal, collection or event went away), bumps
/// `reap_epoch` (an in-place range or owner edit) or moves the selected
/// range's ends. Pins that clear without any of those (parser, scripts, events
/// mid-dispatch, media outside the main document) block the cache.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReapState {
    dom_generation: u64,
    finalized_host_seq: u64,
    reap_epoch: u64,
    traversal_stamp: u64,
    detached_roots_len: usize,
    node_wrappers: usize,
    style_wrappers: usize,
    classlist_wrappers: usize,
    namednodemap_wrappers: usize,
    children_wrappers: usize,
    child_nodes_wrappers: usize,
    dataset_wrappers: usize,
    canvas_ctx_wrappers: usize,
    ranges_len: usize,
    traversals_len: usize,
    collections_len: usize,
    attrs_len: usize,
    template_docs_len: usize,
    owners_len: usize,
    frames_len: usize,
    selection_present: bool,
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
            node_wrappers: h.node_to_obj.len(),
            style_wrappers: h.style_to_obj.len(),
            classlist_wrappers: h.classlist_to_obj.len(),
            namednodemap_wrappers: h.namednodemap_to_obj.len(),
            children_wrappers: h.children_to_obj.len(),
            child_nodes_wrappers: h.child_nodes_to_obj.len(),
            dataset_wrappers: h.dataset_to_obj.len(),
            canvas_ctx_wrappers: h.canvas_ctx_to_obj.len(),
            ranges_len: h.ranges.len(),
            traversals_len: h.traversals.len(),
            collections_len: h.collections.len(),
            attrs_len: h.attrs.nodes.len(),
            template_docs_len: h.documents.template_docs.len(),
            owners_len: h.documents.owners.len(),
            frames_len: h.frames.by_iframe.len(),
            selection_present: h.selection.is_some(),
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
    pub(crate) fn pinned_roots(&self) -> HashSet<NodeId> {
        let wrapped = self.node_to_obj.len().saturating_add(self.shadow.shadow_adopted.len());
        self.pinned_roots_with_cache(wrapped.saturating_mul(ANCESTOR_WALK_DEPTH) >= self.page.dom.node_count())
    }

    /// With `in_doc_fast`, a node in the main document pins it through the
    /// current in-document marks instead of an ancestor walk.
    fn pinned_roots_with_cache(&self, in_doc_fast: bool) -> HashSet<NodeId> {
        let (dom, doc) = (&self.page.dom, self.page.doc);
        let mut roots = HashSet::new();
        let mut pin = |n| {
            roots.insert(if in_doc_fast && dom.is_in_document(doc, n) { doc } else { arena_root(dom, n) });
        };
        if let Some(parser) = &self.page.parser { parser.visit_retained_nodes(&mut pin); }
        for n in self.current_script.iter().map(|&(_, s)| s).chain(self.inline_scripts.iter().copied()).chain(self.pinned_nodes.iter().copied()).chain(self.page.blocking_script.iter().copied())
            .chain(self.page.written_scripts.iter().map(|script| script.node))
            .chain(self.page.pending_script_errors.iter().copied()).chain(self.page.async_scripts.values().copied())
            .chain(self.page.defer_queue.iter().chain(&self.page.ordered_scripts).map(|item| *item.node())) { pin(n); }
        self.modules.pin_nodes(&mut pin);
        self.shadow.pin_nodes(&mut pin);
        self.custom_elements.pin_nodes(&mut pin);
        self.frames.pin_roots(&mut pin);
        self.media.pin_nodes(&mut pin); self.media_playback.pin_nodes(&mut pin);
        for ev in self.live_events.values() {
            for step in &ev.path { pin(step.node); pin(step.target); }
        }
        for action in &self.actions {
            match action {
                HostAction::RunDynamicScript(script) => pin(script.node),
                HostAction::FrameNavigate(iframe) => pin(*iframe),
                _ => {}
            }
        }
        roots
    }

    /// True while a pin source in [`Self::pinned_roots`] is active that can
    /// clear without a change [`ReapState`] sees; a no-op reap then is not cached.
    fn has_transient_reap_pins(&self) -> bool {
        let page = &self.page;
        if page.parser.is_some() || self.current_script.is_some() || !self.inline_scripts.is_empty()
            || !self.pinned_nodes.is_empty() || page.blocking_script.is_some() || !page.written_scripts.is_empty()
            || !page.pending_script_errors.is_empty() || !page.async_scripts.is_empty() || !page.defer_queue.is_empty()
            || !page.ordered_scripts.is_empty() || !self.actions.is_empty() || self.event_dispatch_depth != 0
            || self.modules.has_script_loads()
            || self.frames.by_iframe.values().any(|f| f.counting_load || f.parser.is_some() || f.blocking_script.is_some()
                || !f.defer_scripts.is_empty() || !f.async_scripts.is_empty() || f.modules.has_script_loads())
            || self.live_events.values().any(|ev| !ev.path.is_empty()) {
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
    fn reap_pins(&self, in_doc_fast: bool) -> HashSet<NodeId> {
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
            if owner!=tdoc && (owner==doc || self.node_to_obj.contains_key(&owner) || pins.contains(&owner)){pins.insert(tdoc);}
        }
        for (&n,attr) in &self.attrs.nodes {
            if self.node_to_obj.contains_key(&n) || pins.contains(&n) {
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
        if self.detached_roots.is_empty() || self.transient_mutations_pending { return; }
        let state = ReapState::capture(self);
        // A cached state was taken with no pending records, and records come
        // only with DOM mutations, which bump the generation.
        if self.last_noop_reap == Some(state) { return; }
        // A pending record, namespaced attribute records included, may be the
        // only reference to a detached target until delivery wraps it.
        if !self.observers.is_empty() && (!self.page.dom.observers_with_records().is_empty()
            || self.observers.values().any(|o| !o.extra_records.is_empty())) {
            self.last_noop_reap = None;
            return;
        }
        self.reap_full_walks = self.reap_full_walks.wrapping_add(1);
        let doc = self.page.doc;
        // Many pins: one document DFS (skipped while the tree is unchanged)
        // beats an ancestor walk per pinned node.
        let in_doc_fast = self.collections.len() + self.ranges.len() + self.traversals.len() >= 16
            || self.pinned_nodes.len() + self.live_events.len() >= 16;
        if in_doc_fast { self.page.dom.refresh_in_document_cache(doc); }
        let pins = self.reap_pins(in_doc_fast);
        let dom = &mut self.page.dom;
        let mut freed = HashSet::new();
        for n in std::mem::take(&mut self.detached_roots) {
            if dom.node(n).is_none() || arena_root(dom,n) != n { continue; }
            if pins.contains(&n) { self.detached_roots.insert(n); continue; }
            let nodes = component(dom,n);
            if nodes.iter().any(|n| self.node_to_obj.contains_key(n) || self.style_to_obj.contains_key(n)
                || self.classlist_to_obj.contains_key(n) || self.namednodemap_to_obj.contains_key(n)
                || self.children_to_obj.contains_key(n) || self.child_nodes_to_obj.contains_key(n) || self.dataset_to_obj.contains_key(n)
                || self.canvas_ctx_to_obj.contains_key(n)) { self.detached_roots.insert(n); continue; }
            freed.extend(nodes);
            dom.free_subtree(n);
        }
        if freed.is_empty() {
            // Captured after the pass: it may have dropped attached or freed
            // roots from `detached_roots`.
            self.last_noop_reap = if self.has_transient_reap_pins() { None } else { Some(ReapState::capture(self)) };
            return;
        }
        self.last_noop_reap = None;
        self.documents.prune(&freed);
        self.frames.prune(&freed);
        self.media.prune(&freed); self.media_playback.prune(&freed, &mut self.events_out, &mut self.page.pictures.videos);
        self.events.detached_frame_docs.retain(|n| !freed.contains(n));
        self.attrs.prune(&freed);
        for node in &freed {
            if let Some(surface) = self.canvases.remove(node) {
                self.page.pictures.canvases.remove(node);
                self.events_out.push(RuntimeEvent::Resource(ResourceOp::RemoveCanvas { handle: surface.handle }));
            }
        }
        for obs in self.intersection_observers.values_mut() { obs.prune(&freed); }
        self.shadow.prune_nodes(&freed);
        self.custom_elements.prune_nodes(&freed);
        self.animations.prune_nodes(&freed);
        self.web_anim.prune_nodes(&freed);
        self.page.non_force_async.retain(|n| !freed.contains(n));
        self.input.forget(&freed);
        self.transient_nodes.retain(|n| !freed.contains(n));
        for obs in self.observers.values_mut() { obs.targets.retain(|n| !freed.contains(n)); }
        self.owners.retain(|_,n| !freed.contains(n));
        self.dirty.detached_owners.retain(|n| !freed.contains(n));
        for node in &freed {
            self.styles.elements.remove(node);
            self.styles.before.remove(node);
            self.styles.after.remove(node);
            self.styles.marker.remove(node);
            self.styles.containers.remove(node);
            self.base_styles.elements.remove(node);
            self.base_styles.before.remove(node);
            self.base_styles.after.remove(node);
            self.base_styles.marker.remove(node);
            self.base_styles.containers.remove(node);
        }
        let dom = &mut self.page.dom;
        let controls: Vec<_> = dom.descendants(self.page.doc).filter(|n| dom.element_data(*n).and_then(|e| e.form.as_ref())
            .and_then(|f| f.owner).is_some_and(|owner| freed.contains(&owner))).collect();
        for n in controls { dom.form_state_mut(n).unwrap().owner = None; }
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
}
