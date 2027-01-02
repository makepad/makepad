//! Custom Elements v1: `customElements`, the `HTMLElement` constructor that
//! custom element classes reach through `super()`, upgrades, and the queue
//! of lifecycle callbacks run before a [CEReactions] binding returns.
//!
//! Cost: with no definitions every hook returns at once. With definitions,
//! an insertion or removal walks the moved subtree (shadow trees included);
//! the checkpoint after a turn scans the documents of the windows that have
//! definitions once per DOM generation for elements they can upgrade. A
//! `define` looks at the elements of its name only: the undefined custom
//! elements are listed by name once per DOM generation, and upgrades keep the list.
use crate::element_internals_js::{Association, Internals};
use crate::fetch_js::Capability;
use crate::js_host::{accessor, method, host_parts, with_host, HostClass, WebHost, WrapperKind};
use crate::session::{Events, PageSession};
use makepad_compact_str::CompactStr;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, ObjId, RealmId};
use makepad_web_css::{FastMap, FastSet};
use makepad_web_dom::{Dom, Namespace, NodeId};
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_CE_REACTIONS_PER_TURN: usize = 65_536;

pub(crate) use makepad_web_dom::name_validation::is_valid_registry_name as is_valid_custom_element_name;

pub(crate) struct CustomElementDef {
    pub name: String,
    /// The window whose registry this is: nodes of its documents take it.
    pub realm: RealmId,
    pub ctor: ObjId,
    pub proto: ObjId,
    pub observed_attrs: Vec<String>,
    pub connected_cb: Option<ObjId>,
    pub disconnected_cb: Option<ObjId>,
    pub connected_move_cb: Option<ObjId>,
    pub adopted_cb: Option<ObjId>,
    pub attr_changed_cb: Option<ObjId>,
    pub form_associated_cb: Option<ObjId>,
    pub form_disabled_cb: Option<ObjId>,
    pub form_reset_cb: Option<ObjId>,
    /// `disabledFeatures` names `"shadow"`: the element takes no shadow root.
    pub shadow_disabled: bool,
    /// `disabledFeatures` names `"internals"`: `attachInternals()` refuses.
    pub internals_disabled: bool,
    pub form_associated: bool,
}

impl CustomElementDef {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        for f in [Some(self.ctor), Some(self.proto), self.connected_cb, self.disconnected_cb, self.connected_move_cb, self.adopted_cb,
            self.attr_changed_cb, self.form_associated_cb, self.form_disabled_cb, self.form_reset_cb].into_iter().flatten() {
            tr.mark_obj(f);
        }
    }
}

pub(crate) enum ReactionKind {
    /// Takes the definition the registry of this realm has for the element.
    Upgrade(RealmId),
    /// An element the document parser created after its definition was installed.
    ParserUpgrade(RealmId),
    Connected,
    Disconnected,
    ConnectedMove,
    Adopted { from: NodeId, to: NodeId },
    AttrChanged { name: String, old: Option<String>, new: Option<String> },
    FormAssociated(Option<NodeId>),
    FormDisabled(bool),
    FormReset,
}

pub(crate) enum ConstructionEntry {
    Upgrade { node: NodeId, ctor: ObjId },
    AlreadyConstructed,
}

/// The undefined custom elements of a document by name, each list in shadow-including tree order.
struct CandidatesByName {
    doc: NodeId,
    /// [`Dom::custom_element_generation`] of the tree the lists were read from, or since when
    /// only elements in them were upgraded: those stay listed, and are passed over.
    generation: u64,
    names: FastMap<CompactStr, Vec<NodeId>>,
}

#[derive(Default)]
pub(crate) struct CustomElementsState {
    pub registry_obj: Option<ObjId>,
    /// Each name's definitions, one per window that defined it.
    pub by_name: HashMap<String, Vec<CustomElementDef>>,
    pub by_ctor: HashMap<ObjId, (RealmId, String)>,
    /// One promise per name still undefined, shared by its `whenDefined` calls.
    pub when_defined: HashMap<(RealmId, String), Capability>,
    /// The registry each upgraded element's definition came from. Adoption
    /// does not change it.
    element_realms: FastMap<NodeId, RealmId>,
    pub construction_stack: Vec<ConstructionEntry>,
    /// Documents whose parser is currently invoking a custom element constructor.
    pub parser_constructors: Vec<NodeId>,
    /// Per-element custom element reaction queues (HTML §4.13.5).
    pub element_reactions: HashMap<NodeId, VecDeque<ReactionKind>>,
    /// The current element queue at the top of the [CEReactions] stack.
    pub current_queue: VecDeque<NodeId>,
    /// Active element queues currently being invoked (outer frames sit below nested ones).
    pub reaction_stack: Vec<VecDeque<NodeId>>,
    turn_reactions: usize,
    /// A `define` is reading its class right now.
    defining: bool,
    /// Elements whose constructor has not returned, or threw: they take no reactions, and are
    /// never upgraded again.
    failed: HashSet<NodeId>,
    scanned_generation: Option<u64>,
    by_candidate_name: Option<CandidatesByName>,
    /// Elements the upgrade scans have looked at: the undefined custom elements, however
    /// large the documents around them.
    pub(crate) scanned_candidates: usize,
    /// The constructed form-associated elements.
    pub associated: HashMap<NodeId, Association>,
    /// Those whose form owner or disabled state may have changed since their callbacks ran.
    pub reassociate: Vec<NodeId>,
    pub internals: HashMap<NodeId, Internals>,
}

impl CustomElementsState {
    pub(crate) fn enqueue(&mut self, node: NodeId, kind: ReactionKind) {
        if self.failed.contains(&node) { return; }
        self.element_reactions.entry(node).or_default().push_back(kind);
        self.current_queue.push_back(node);
    }

    /// The definition of `name` in the registry of `realm`.
    pub(crate) fn def(&self, name: &str, realm: RealmId) -> Option<&CustomElementDef> {
        self.by_name.get(name)?.iter().find(|d| d.realm == realm)
    }

    pub(crate) fn save_mark(&self) -> usize {
        self.current_queue.len()
    }

    pub(crate) fn rollback(&mut self, mark: usize) {
        while self.current_queue.len() > mark {
            if let Some(node) = self.current_queue.pop_back() {
                if let Some(q) = self.element_reactions.get_mut(&node) {
                    q.pop_back();
                    if q.is_empty() {
                        self.element_reactions.remove(&node);
                    }
                }
            }
        }
    }

    fn pop_reaction(&mut self, node: NodeId) -> Option<ReactionKind> {
        let q = self.element_reactions.get_mut(&node)?;
        let kind = q.pop_front();
        if q.is_empty() {
            self.element_reactions.remove(&node);
        }
        kind
    }

    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        if let Some(r) = self.registry_obj { tr.mark_obj(r); }
        for d in self.by_name.values().flatten() { d.trace(tr); }
        for cap in self.when_defined.values() { cap.trace(tr); }
        for e in &self.construction_stack {
            if let ConstructionEntry::Upgrade { ctor, .. } = e { tr.mark_obj(*ctor); }
        }
    }

    pub fn pin_nodes(&self, pin: &mut impl FnMut(NodeId)) {
        for (&n, queue) in &self.element_reactions {
            pin(n);
            for r in queue {
                match r {
                    ReactionKind::FormAssociated(Some(form)) => pin(*form),
                    ReactionKind::Adopted { from, to } => { pin(*from); pin(*to); }
                    _ => {}
                }
            }
        }
        for &n in self.current_queue.iter().chain(self.reaction_stack.iter().flatten()) { pin(n); }
        for &doc in &self.parser_constructors { pin(doc); }
        for e in &self.construction_stack {
            if let ConstructionEntry::Upgrade { node, .. } = e { pin(*node); }
        }
    }

    pub fn prune_nodes(&mut self, freed: &FastSet<NodeId>) {
        self.element_reactions.retain(|n, _| !freed.contains(n));
        self.current_queue.retain(|n| !freed.contains(n));
        for q in &mut self.reaction_stack {
            q.retain(|n| !freed.contains(n));
        }
        self.failed.retain(|n| !freed.contains(n));
        if self.by_candidate_name.as_ref().is_some_and(|c| freed.contains(&c.doc)) { self.by_candidate_name = None; }
        self.element_realms.retain(|n, _| !freed.contains(n));
        self.associated.retain(|n, _| !freed.contains(n));
        self.reassociate.retain(|n| !freed.contains(n));
        self.internals.retain(|n, _| !freed.contains(n));
    }

    /// The window of `realm` is gone, with its registry.
    pub(crate) fn forget_realm(&mut self, realm: RealmId) {
        self.element_realms.retain(|_, r| *r != realm);
        self.element_reactions.retain(|_, queue| {
            queue.retain(|r| !matches!(r, ReactionKind::Upgrade(r) | ReactionKind::ParserUpgrade(r) if *r == realm));
            !queue.is_empty()
        });
    }
}

impl WebHost {
    /// The registry that defines `n`: the one that upgraded it, else its document's. A document
    /// no window shows has none.
    fn element_registry(&self, n: NodeId) -> Option<RealmId> {
        self.custom_elements.element_realms.get(&n).copied()
            .or_else(|| self.document_registry(self.owner_document(n)))
    }

    /// The realm whose registry the elements of `doc` are looked up in.
    fn document_registry(&self, doc: NodeId) -> Option<RealmId> {
        (doc == self.page.doc || self.frames.by_doc.contains_key(&doc)).then(|| self.doc_realm_id(doc))
    }

    /// The document whose elements the registry of `realm` defines, while its window shows it.
    fn registry_document(&self, realm: RealmId) -> Option<NodeId> {
        let doc = self.frames.isolated_realms.get(&realm).map_or(self.page.doc, |r| r.doc);
        (self.document_registry(doc) == Some(realm)).then_some(doc)
    }

    /// DOM "connected": the shadow-including root of `n` is a document, whichever it is.
    fn in_a_document(&self, n: NodeId) -> bool {
        let dom = &self.page.dom;
        dom.node(dom.composed_root(n)).is_some_and(|root| root.is_document())
    }

    /// The definition an HTML element's tag names, when it has one.
    pub(crate) fn element_definition(&self, n: NodeId) -> Option<&CustomElementDef> {
        let e = self.page.dom.element_data(n).filter(|e| e.ns == Namespace::Html)?;
        if !self.custom_elements.by_name.contains_key(e.tag.as_str()) { return None; }
        self.custom_elements.def(&e.tag, self.element_registry(n)?)
    }

    /// The registry with the definition that can upgrade the element `n` now.
    fn upgrade_from(&self, n: NodeId) -> Option<RealmId> {
        if self.page.dom.element_data(n).is_none_or(|e| e.custom_defined) { return None; }
        self.element_definition(n).map(|d| d.realm)
    }

    /// Upgrade reactions for the undefined custom elements under `root`, in shadow-including
    /// tree order. The DOM's candidate index skips every branch without one.
    fn enqueue_upgrades(&mut self, root: NodeId) {
        let candidates = self.page.dom.custom_element_candidates(root);
        self.custom_elements.scanned_candidates += candidates.len();
        for n in candidates {
            if let Some(realm) = self.upgrade_from(n) { self.custom_elements.enqueue(n, ReactionKind::Upgrade(realm)); }
        }
    }

    /// Upgrade reactions for the elements of `doc` named `name`, which was just defined.
    fn enqueue_defined(&mut self, doc: NodeId, name: &str) {
        let (dom, ce) = (&self.page.dom, &mut self.custom_elements);
        let generation = dom.custom_element_generation();
        if ce.by_candidate_name.as_ref().is_none_or(|c| c.doc != doc || c.generation != generation) {
            let candidates = dom.custom_element_candidates(doc);
            ce.scanned_candidates += candidates.len();
            let mut names: FastMap<CompactStr, Vec<NodeId>> = FastMap::default();
            for n in candidates {
                let Some(e) = dom.element_data(n) else { continue };
                names.entry(e.tag.clone()).or_default().push(n);
            }
            ce.by_candidate_name = Some(CandidatesByName { doc, generation, names });
        }
        // The registry takes a name once, so its elements are not asked for again.
        let nodes = ce.by_candidate_name.as_mut().and_then(|c| c.names.remove(name)).unwrap_or_default();
        for n in nodes {
            if let Some(realm) = self.upgrade_from(n) { self.custom_elements.enqueue(n, ReactionKind::Upgrade(realm)); }
        }
    }

    /// Records whether the definition of `n`, an element being upgraded, has run.
    fn set_upgraded(&mut self, n: NodeId, defined: bool) {
        let before = self.page.dom.custom_element_generation();
        self.page.dom.set_custom_defined(n, defined);
        if let Some(c) = self.custom_elements.by_candidate_name.as_mut().filter(|c| c.generation == before) {
            c.generation = self.page.dom.custom_element_generation();
        }
    }
}

/// The shadow-including inclusive descendants of `root`, in shadow-including
/// tree order (a host's shadow tree before its children). Template contents
/// are other documents' and stay out.
pub(crate) fn shadow_including(dom: &Dom, root: NodeId) -> Vec<NodeId> {
    let (mut out, mut stack) = (Vec::new(), vec![root]);
    while let Some(n) = stack.pop() {
        out.push(n);
        stack.extend(dom.children_rev(n));
        stack.extend(dom.shadow_root(n));
    }
    out
}

// ----- hooks called by the DOM bindings -----

/// Before `node` leaves its parent: slot signals, and disconnected
/// callbacks for the custom elements leaving the document.
pub(crate) fn removing(h: &mut WebHost, node: NodeId) {
    if h.page.dom.parent(node).is_none() { return; }
    h.owners_changed(node);
    // Pointer Events: removal releases capture (`moveBefore` does not come here).
    if h.input.capture.is_some_and(|t| h.page.dom.is_shadow_including_ancestor(node, t)) {
        h.input.capture = None;
    }
    // The transitions and animations on it and in it end, also when it comes back elsewhere.
    h.animations.note_removed(node);
    for f in h.frames.by_iframe.values_mut() { f.render.animations.note_removed(node); }
    // A wheel turned over it goes on to what is there without it.
    if h.input.wheel_transaction.as_ref().is_some_and(|w| h.page.dom.is_shadow_including_ancestor(node, w.target)) {
        h.input.wheel_transaction = None;
    }
    crate::shadow_js::signal_for(h, node);
    crate::shadow_js::signal_slots_in(h, node);
    crate::media_js::picture_child_mutated(h, node);
    // HTML removing steps: a removed element leaves the top layer.
    if h.media.top_layer_set().is_some() {
        let dom = &h.page.dom;
        let gone = |n: NodeId| dom.contains(node, n);
        let media = &mut h.media;
        media.modal_dialogs.retain(|&n| !gone(n));
        media.open_popovers.retain(|&n| !gone(n));
        if let Some(n) = media.fullscreen_element.filter(|&n| dom.is_shadow_including_ancestor(node, n)) {
            media.fullscreen_element = None;
            let doc = h.owner_document(n);
            h.media_playback.pending_node_events.push_back((doc, "fullscreenchange"));
        }
        h.dirty.style = true;
    }
    if h.custom_elements.by_name.is_empty() || !h.in_a_document(node) { return; }
    for n in shadow_including(&h.page.dom, node) {
        let defined = h.page.dom.element_data(n).is_some_and(|e| e.custom_defined);
        if defined && h.element_definition(n).is_some_and(|d| d.disconnected_cb.is_some()) {
            h.custom_elements.enqueue(n, ReactionKind::Disconnected);
        }
    }
}

/// `node` moved from the document `from` to another: its nodes keep the realm
/// they were made in, and `adoptedCallback` is queued for every defined
/// element in its shadow-including subtree.
pub(crate) fn adopting(h: &mut WebHost, node: NodeId, from: NodeId, to: NodeId) {
    h.keep_creation_realms(node, from, to);
    h.drop_adopted_sheets(node, from, to);
    if h.custom_elements.by_name.is_empty() { return; }
    for n in shadow_including(&h.page.dom, node) {
        let defined = h.page.dom.element_data(n).is_some_and(|e| e.custom_defined);
        if defined && h.element_definition(n).is_some_and(|d| d.adopted_cb.is_some()) {
            h.custom_elements.enqueue(n, ReactionKind::Adopted { from, to });
        }
    }
}

/// Before `nodes` are inserted into `parent`: those from another document are
/// adopted by the parent's.
pub(crate) fn adopting_into(h: &mut WebHost, nodes: &[NodeId], parent: NodeId) {
    if h.frames.by_doc.is_empty() && h.documents.realms.is_empty() && h.custom_elements.by_name.is_empty() { return; }
    let to = h.owner_document(parent);
    for &n in nodes {
        let from = h.owner_document(n);
        if from != to { adopting(h, n, from, to); }
    }
}

/// After `node` was inserted: slot signals, then connected callbacks or
/// upgrades for the custom elements it brought into the document.
pub(crate) fn inserted(h: &mut WebHost, node: NodeId) {
    h.owners_changed(node);
    crate::shadow_js::signal_for(h, node);
    crate::shadow_js::signal_slots_in(h, node);
    crate::media_js::picture_child_mutated(h, node);
    if h.custom_elements.by_name.is_empty() || !h.in_a_document(node) { return; }
    for n in shadow_including(&h.page.dom, node) {
        let Some(connected) = h.element_definition(n).map(|d| d.connected_cb.is_some()) else { continue };
        if h.page.dom.element_data(n).is_some_and(|e| e.custom_defined) {
            if connected { h.custom_elements.enqueue(n, ReactionKind::Connected); }
        } else if let Some(realm) = h.upgrade_from(n) {
            h.custom_elements.enqueue(n, ReactionKind::Upgrade(realm));
        }
    }
}

/// After `node` was atomically moved via `moveBefore`: slot signals and
/// `connectedMoveCallback` (or `disconnectedCallback` + `connectedCallback`).
pub(crate) fn moved(h: &mut WebHost, node: NodeId) {
    h.owners_changed(node);
    crate::shadow_js::signal_for(h, node);
    crate::shadow_js::signal_slots_in(h, node);
    if h.custom_elements.by_name.is_empty() || !h.in_a_document(node) { return; }
    for n in shadow_including(&h.page.dom, node) {
        let Some((has_move, has_disc, has_conn)) = h.element_definition(n).map(|d| {
            (d.connected_move_cb.is_some(), d.disconnected_cb.is_some(), d.connected_cb.is_some())
        }) else { continue };
        let ce = &mut h.custom_elements;
        if h.page.dom.element_data(n).is_some_and(|e| e.custom_defined) {
            if has_move {
                ce.enqueue(n, ReactionKind::ConnectedMove);
            } else {
                if has_disc { ce.enqueue(n, ReactionKind::Disconnected); }
                if has_conn { ce.enqueue(n, ReactionKind::Connected); }
            }
        }
    }
}

/// Queues upgrades for the elements a fragment parser just made.
pub(crate) fn upgrade_new(h: &mut WebHost, root: NodeId) {
    if h.custom_elements.by_name.is_empty() { return; }
    h.enqueue_upgrades(root);
}

/// Sets (`Some`) or removes an attribute, queueing `attributeChangedCallback`
/// for an observed one and slot signals for `slot` and a slot's `name`.
pub(crate) fn set_attr(h: &mut WebHost, n: NodeId, name: &str, value: Option<&str>) {
    let old = h.page.dom.get_attr(n, name).map(str::to_owned);
    if old.is_none() && value.is_none() { return; }
    if let (Some(old), None) = (&old,value) {h.attrs.removed(n,name,old);}
    if name == "open" && old.is_some() != value.is_some() && h.page.dom.is_element(n, Namespace::Html, "details") {
        h.queue_details_toggle(n, old.is_some());
    }
    let slotting = name == "slot";
    if slotting { crate::shadow_js::signal_for(h, n); }
    match value {
        Some(v) => {
            h.page.dom.set_attr(n, name, v);
            h.attrs.sync_plain_set(n, name, v);
        }
        None => h.page.dom.remove_attr(n, name),
    }
    if (name == "src" || name == "href") && value.is_some() { crate::scripts::script_connected(h,n); }
    if name == "async" && old.is_none() && value.is_some() && h.page.dom.is_element(n,Namespace::Html,"script") {
        h.page.non_force_async.insert(n);
    }
    if slotting { crate::shadow_js::signal_for(h, n); }
    if name == "name" { crate::shadow_js::signal_renamed(h, n); }
    match name {
        "form" | "disabled" => h.owners_changed(n),
        "id" => h.named_owners_changed(),
        _ => {}
    }
    if !h.page.dom.element_data(n).is_some_and(|e| e.custom_defined) { return; }
    let observed = h.element_definition(n).is_some_and(|d| d.attr_changed_cb.is_some() && d.observed_attrs.iter().any(|a| a == name));
    if observed {
        h.custom_elements.enqueue(n, ReactionKind::AttrChanged { name: name.into(), old, new: value.map(str::to_owned) });
    }
}

/// The end of a [CEReactions] binding: runs the queued callbacks, schedules
/// `slotchange`, then lets mutation observers know.
pub(crate) fn mutated(cx: &mut JsContext, value: JsValue) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root(value);
    let result = with_host(cx, |_, h| { crate::media_js::run_image_updates(h); Ok(()) })
        .and_then(|_| crate::scripts::run_connected_scripts(cx)).and_then(|_| drain_reactions(cx))
        .and_then(|_| crate::shadow_js::schedule_slotchange(cx));
    cx.root_reset(mark);
    result?;
    crate::observers_js::mutated(cx, value)
}

// ----- reactions -----

/// HTML §4.13.5 "Invoke custom element reactions": pops the current element
/// queue off the [CEReactions] stack and drains each element's own reaction
/// queue in order. Nested [CEReactions] operate on a fresh element queue while
/// sharing each element's per-element reaction queue, so a reaction already
/// drained by an inner operation is never re-invoked by an outer frame.
pub(crate) fn drain_reactions(cx: &mut JsContext) -> JsResult<()> {
    let (has_work, is_outer) = with_host(cx, |_, h| {
        h.reassociate();
        let ce = &mut h.custom_elements;
        if ce.current_queue.is_empty() {
            return Ok((false, false));
        }
        let is_outer = ce.reaction_stack.is_empty();
        let queue = std::mem::take(&mut ce.current_queue);
        ce.reaction_stack.push(queue);
        Ok((true, is_outer))
    })?;
    if !has_work { return Ok(()); }
    let result = loop {
        let node = match with_host(cx, |_, h| {
            let Some(frame) = h.custom_elements.reaction_stack.last_mut() else { return Ok(None); };
            Ok(frame.pop_front())
        }) {
            Ok(Some(n)) => n,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        let step = loop {
            let next = match with_host(cx, |_, h| {
                let ce = &mut h.custom_elements;
                let Some(kind) = ce.pop_reaction(node) else { return Ok(None); };
                ce.turn_reactions += 1;
                if ce.turn_reactions > MAX_CE_REACTIONS_PER_TURN {
                    ce.element_reactions.clear();
                    ce.current_queue.clear();
                    ce.reaction_stack.clear();
                    h.js_errors += 1;
                    h.console(3, "Custom element reaction limit exceeded".into());
                    return Ok(None);
                }
                Ok(Some(kind))
            }) {
                Ok(Some(k)) => k,
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            let ran = match next {
                ReactionKind::Upgrade(realm) => upgrade(cx, node, realm, false),
                ReactionKind::ParserUpgrade(realm) => upgrade(cx, node, realm, true),
                other => callback(cx, node, other),
            };
            if let Err(e) = ran { break Err(e); }
        };
        if let Err(e) = step { break Err(e); }
    };
    let _ = with_host(cx, |_, h| {
        h.custom_elements.reaction_stack.pop();
        if is_outer {
            h.custom_elements.turn_reactions = 0;
        }
        Ok(())
    });
    result
}

fn callback(cx: &mut JsContext, node: NodeId, kind: ReactionKind) -> JsResult<()> {
    let mark = cx.root_mark();
    let call = with_host(cx, |vm, h| {
        if !h.page.dom.element_data(node).is_some_and(|e| e.custom_defined) { return Ok(None); }
        let Some(d) = h.element_definition(node) else { return Ok(None) };
        let cb = match &kind {
            ReactionKind::Connected => d.connected_cb,
            ReactionKind::Disconnected => d.disconnected_cb,
            ReactionKind::ConnectedMove => d.connected_move_cb,
            ReactionKind::Adopted { .. } => d.adopted_cb,
            ReactionKind::AttrChanged { .. } => d.attr_changed_cb,
            ReactionKind::FormAssociated(_) => d.form_associated_cb,
            ReactionKind::FormDisabled(_) => d.form_disabled_cb,
            ReactionKind::FormReset => d.form_reset_cb,
            ReactionKind::Upgrade(_) | ReactionKind::ParserUpgrade(_) => None,
        };
        let Some(cb) = cb else { return Ok(None) };
        let this = h.wrap_node(vm, node);
        vm.temp_roots.push(this);
        let mut args = Vec::new();
        if let ReactionKind::AttrChanged { name, old, new } = &kind {
            for s in [Some(name), old.as_ref(), new.as_ref()] {
                let v = s.map_or(JsValue::NULL, |s| vm.new_string(s));
                vm.temp_roots.push(v);
                args.push(v);
            }
            args.push(JsValue::NULL);
        }
        match kind {
            ReactionKind::FormAssociated(form) => args.push(form.map_or(JsValue::NULL, |f| h.wrap_node(vm, f))),
            ReactionKind::FormDisabled(disabled) => args.push(JsValue::from_bool(disabled)),
            ReactionKind::Adopted { from, to } => args.extend([from, to].map(|doc| h.wrap_node(vm, doc))),
            _ => {}
        }
        Ok(Some((cb, this, args)))
    });
    let result = match call {
        Ok(Some((cb, this, args))) => match cx.call(JsValue::from_obj(cb), this, &args) {
            Ok(_) => Ok(()),
            Err(JsException::Thrown(e)) => report_thrown(cx, cb, e),
            Err(e) => Err(e),
        },
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    };
    cx.root_reset(mark);
    result
}

/// Reports `e`, which the constructor or callback `thrower` threw, to the window that made that.
fn report_thrown(cx: &mut JsContext, thrower: ObjId, e: JsValue) -> JsResult<()> {
    cx.root(e);
    let window = with_host(cx, |vm, h| Ok(crate::frames_nav::listener_realm(vm, h, thrower).map_or_else(|| h.frames.root_global_or(vm), |r| r.1)))?;
    crate::events_extra::report_exception_on(cx, Some(window), e, "", 0, 0)
}

/// HTML's "upgrade an element": queues its observed attributes and, when connected,
/// `connectedCallback`, then runs the constructor over it. What the constructor does to the
/// element queues nothing, and one that throws leaves nothing queued.
fn upgrade(cx: &mut JsContext, n: NodeId, realm: RealmId, parser: bool) -> JsResult<()> {
    let found = with_host(cx, |vm, h| {
        let Some(e) = h.page.dom.element_data(n).filter(|e| !e.custom_defined) else { return Ok(None) };
        let Some(d) = h.custom_elements.def(&e.tag, realm).filter(|_| !h.custom_elements.failed.contains(&n)) else { return Ok(None) };
        let mut queue = VecDeque::new();
        if d.attr_changed_cb.is_some() {
            queue.extend(e.attrs.iter().filter(|a| d.observed_attrs.iter().any(|o| a.name == *o))
                .map(|a| ReactionKind::AttrChanged { name: a.name.to_string(), old: None, new: Some(a.value.to_string()) }));
        }
        if d.connected_cb.is_some() && h.in_a_document(n) { queue.push_back(ReactionKind::Connected); }
        let (ctor, refused) = (d.ctor, d.shadow_disabled && h.page.dom.shadow_root(n).is_some());
        let doc = parser.then(|| h.owner_document(n));
        let ce = &mut h.custom_elements;
        if let Some(doc) = doc { ce.parser_constructors.push(doc); }
        ce.failed.insert(n);
        ce.element_realms.insert(n, realm);
        if !queue.is_empty() { ce.element_reactions.entry(n).or_default().append(&mut queue); }
        ce.construction_stack.push(ConstructionEntry::Upgrade { node: n, ctor });
        Ok(Some((ctor, refused.then(|| h.dom_exception(vm, "NotSupportedError", "This element's definition disables shadow trees and it has one")))))
    })?;
    let Some((ctor, refusal)) = found else { return Ok(()) };
    let c = JsValue::from_obj(ctor);
    let mark = cx.root_mark();
    let result = refusal.map_or_else(|| cx.construct(c, &[], c), Err);
    // At an empty script stack, constructor cleanup includes a checkpoint
    // while this document's dynamic markup insertion counter is still set.
    let result = if parser { crate::events_js::after_callback(cx, result) } else { result };
    if let Ok(v) = result { cx.root(v); }
    let outcome = with_host(cx, |vm, h| {
        h.custom_elements.construction_stack.pop();
        if parser { h.custom_elements.parser_constructors.pop(); }
        let same = result.as_ref().is_ok_and(|v| v.as_obj().is_some() && v.as_obj() == h.wrapper(n, WrapperKind::Node));
        let done = same && h.page.dom.element_data(n).is_some_and(|e| e.custom_defined);
        if !done {
            h.set_upgraded(n, false);
            let ce = &mut h.custom_elements;
            ce.associated.remove(&n);
            ce.element_reactions.remove(&n);
            ce.element_realms.remove(&n);
            return Ok(if result.is_ok() { Some(vm.type_error("Custom element constructor did not return the upgraded element")) } else { None });
        }
        h.custom_elements.failed.remove(&n);
        if h.page.dom.element_data(n).is_some_and(|e| e.form_associated) {
            h.associate(n);
            h.custom_elements.reassociate.push(n);
            h.reassociate();
        }
        Ok(None)
    });
    let reported = match (outcome, result) {
        (Err(e), _) => Err(e),
        (Ok(Some(JsException::Thrown(e))), _) | (Ok(None), Err(JsException::Thrown(e))) => report_thrown(cx, ctor, e),
        (Ok(Some(e)), _) | (Ok(None), Err(e)) => Err(e),
        (Ok(None), Ok(_)) => Ok(()),
    };
    cx.root_reset(mark);
    reported
}

// ----- HTMLElement and the registry -----

/// `HTMLElement` as `super()` reaches it: finishes an upgrade in progress,
/// or makes a new element for `new MyElement()`.
pub(crate) fn html_element(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    crate::dom_bindings::maybe_reap_dom(cx, 1)?;
    let nt = cx.vm.native_new_target;
    let found = with_host(cx, |vm, h| {
        let def = nt.as_obj().and_then(|nt| h.custom_elements.by_ctor.get(&nt)).and_then(|(realm, n)| h.custom_elements.def(n, *realm));
        let Some(def) = def else { return Err(vm.type_error("Illegal constructor")) };
        let (name, proto, ctor, realm, in_forms) = (def.name.clone(), def.proto, def.ctor, def.realm, def.form_associated);
        let mut upgrading = None;
        if let Some(entry) = h.custom_elements.construction_stack.last_mut() {
            if let ConstructionEntry::Upgrade { node, ctor: c } = *entry {
                if c == ctor {
                    *entry = ConstructionEntry::AlreadyConstructed;
                    upgrading = Some(node);
                }
            }
        }
        let Some(node) = upgrading else { return Ok(Ok((name, proto, realm, in_forms))) };
        // Adopted by the document of another window since: the registry there has no such class.
        if h.document_registry(h.owner_document(node)).is_some_and(|r| r != realm) { return Err(vm.type_error("Illegal constructor")); }
        // The existing wrapper keeps its identity and takes the class's prototype.
        h.set_upgraded(node, true);
        if in_forms { h.associate(node); }
        let wrapper = h.wrap_node(vm, node);
        set_wrapper_proto(vm, wrapper, proto);
        Ok(Err(wrapper))
    })?;
    let (name, proto, realm, in_forms) = match found { Err(upgraded) => return Ok(upgraded), Ok(def) => def };
    let proto = cx.prototype_for_new(nt, proto)?;
    let (vm, h) = host_parts(cx)?;
    if h.page.dom.node_count() >= h.config.max_dom_nodes { return Err(vm.range_error("DOM node limit exceeded")); }
    let n = h.page.dom.create_element(Namespace::Html, &name);
    h.page.dom.set_custom_defined(n, true);
    if in_forms { h.associate(n); }
    h.detached_roots.insert(n);
    h.custom_elements.element_realms.insert(n, realm);
    // The new element belongs to the document of the registry's window.
    let doc = h.frames.isolated_realms.get(&realm).map_or(h.page.doc, |r| r.doc);
    h.set_owner(n, doc);
    let wrapper = h.wrap_node(vm, n);
    set_wrapper_proto(vm, wrapper, proto);
    Ok(wrapper)
}

/// Gives an element's wrapper its class's prototype; an exotic wrapper keeps it on its target.
fn set_wrapper_proto(vm: &mut Vm, wrapper: JsValue, proto: ObjId) {
    let object = wrapper.as_obj().unwrap();
    let object = vm.proxy_info(object).and_then(|p| p.target).unwrap_or(object);
    vm.set_object_proto(object, Some(proto));
}

/// `createElement` of a defined name in `doc`: runs the constructor. When that throws or makes
/// something else, the error is reported and an `HTMLUnknownElement` takes the element's place.
/// `None` when `name` is not defined.
pub(crate) fn create_defined(cx: &mut JsContext, doc: NodeId, name: &str) -> JsResult<Option<JsValue>> {
    let found = with_host(cx, |_, h| {
        Ok(h.document_registry(doc).and_then(|realm| h.custom_elements.def(name, realm)).map(|d| d.ctor))
    })?;
    let Some(ctor) = found else { return Ok(None) };
    let c = JsValue::from_obj(ctor);
    let mark = cx.root_mark();
    let made = cx.construct(c, &[], c).and_then(|v| {
        cx.root(v);
        let (vm, h) = host_parts(cx)?;
        let dom = &h.page.dom;
        let new = h.try_id(vm, v, HostClass::Node).map(crate::shadow_js::node_id)
            .and_then(|n| Some((n, dom.element_data(n).filter(|e| e.ns == Namespace::Html)?)))
            .map(|(n, e)| e.attrs.is_empty() && dom.first_child(n).is_none() && dom.parent(n).is_none()
                && h.owner_document(n) == doc && e.tag == name);
        match new {
            Some(true) => Ok(v),
            Some(false) => Err(h.dom_exception(vm, "NotSupportedError",
                "A custom element constructor must return an element of its name with no attributes, children, parent or other document")),
            None => Err(vm.type_error("A custom element constructor must return an HTMLElement")),
        }
    });
    let result = match made {
        Err(JsException::Thrown(e)) => report_thrown(cx, ctor, e).and_then(|_| with_host(cx, |vm, h| {
            crate::dom_bindings::reserve(vm, h, 1)?;
            let n = h.page.dom.create_element(Namespace::Html, name);
            h.own_detached(n, doc);
            h.custom_elements.failed.insert(n);
            let wrapper = h.wrap_node(vm, n);
            set_wrapper_proto(vm, wrapper, h.proto_for_realm(h.doc_realm_id(doc), "HTMLUnknownElement"));
            Ok(wrapper)
        })),
        made => made,
    };
    cx.root_reset(mark);
    result.map(Some)
}

fn define(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let name = cx.to_string(crate::js_host::arg(a, 0))?.to_string();
    let ctor = crate::js_host::arg(a, 1);
    if !cx.vm.is_constructor(ctor) { return Err(cx.vm.type_error("customElements.define: not a constructor")); }
    let ctor_obj = ctor.as_obj().unwrap();
    let realm = cx.vm.current_realm();
    let taken = |h: &WebHost| h.custom_elements.def(&name, realm).is_some()
        || h.custom_elements.by_ctor.get(&ctor_obj).is_some_and(|(r, _)| *r == realm);
    with_host(cx, |vm, h| {
        if !is_valid_custom_element_name(&name) { return Err(h.dom_exception(vm, "SyntaxError", "Invalid custom element name")); }
        if taken(h) || h.custom_elements.defining {
            return Err(h.dom_exception(vm, "NotSupportedError", "This name or constructor is already defined"));
        }
        if h.custom_elements.by_ctor.len() >= h.config.max_custom_elements {
            return Err(h.dom_exception(vm, "QuotaExceededError", "Too many custom element definitions"));
        }
        Ok(())
    })?;
    let options = crate::js_host::arg(a, 2);
    if options.is_object() && !cx.get_named(options, "extends")?.is_undefined() {
        return with_host(cx, |vm, h| Err(h.dom_exception(vm, "NotSupportedError", "Customized built-in elements are not supported")));
    }
    with_host(cx, |_, h| { h.custom_elements.defining = true; Ok(()) })?;
    let mark = cx.root_mark();
    let read = (|| -> JsResult<CustomElementDef> {
        let proto = cx.get_v(ctor, Atom::PROTOTYPE)?;
        let Some(proto_obj) = proto.as_obj() else { return Err(cx.vm.type_error("Custom element prototype is not an object")) };
        cx.root(proto);
        let callback = |cx: &mut JsContext, key: &str| {
            let v = cx.get_named(proto, key)?;
            if v.is_undefined() { return Ok(None); }
            if !cx.vm.is_callable(v) { return Err(cx.vm.type_error(&format!("{key} is not a function"))); }
            cx.root(v);
            Ok(v.as_obj())
        };
        let mut def = CustomElementDef {
            name: name.clone(), realm, ctor: ctor_obj, proto: proto_obj, observed_attrs: Vec::new(),
            connected_cb: callback(cx, "connectedCallback")?, disconnected_cb: callback(cx, "disconnectedCallback")?,
            connected_move_cb: callback(cx, "connectedMoveCallback")?, adopted_cb: callback(cx, "adoptedCallback")?,
            attr_changed_cb: callback(cx, "attributeChangedCallback")?,
            form_associated_cb: None, form_disabled_cb: None, form_reset_cb: None,
            shadow_disabled: false, internals_disabled: false, form_associated: false,
        };
        if def.attr_changed_cb.is_some() {
            let list = cx.get_named(ctor, "observedAttributes")?;
            if !list.is_undefined() {
                crate::web_apis::for_each_iterable(cx, list, |cx, v| { def.observed_attrs.push(cx.to_string(v)?.to_string()); Ok(()) })?;
            }
        }
        let disabled = cx.get_named(ctor, "disabledFeatures")?;
        if !disabled.is_undefined() {
            crate::web_apis::for_each_iterable(cx, disabled, |cx, v| {
                match &*cx.to_string(v)? {
                    "shadow" => def.shadow_disabled = true,
                    "internals" => def.internals_disabled = true,
                    _ => {}
                }
                Ok(())
            })?;
        }
        let associated = cx.get_named(ctor, "formAssociated")?;
        def.form_associated = cx.vm.truthy(associated);
        if def.form_associated {
            def.form_associated_cb = callback(cx, "formAssociatedCallback")?;
            def.form_reset_cb = callback(cx, "formResetCallback")?;
            def.form_disabled_cb = callback(cx, "formDisabledCallback")?;
            // No form restores its controls here: this one is only held to being a function.
            callback(cx, "formStateRestoreCallback")?;
        }
        Ok(def)
    })();
    let cap = with_host(cx, |vm, h| {
        h.custom_elements.defining = false;
        let def = read?;
        if taken(h) { return Err(h.dom_exception(vm, "NotSupportedError", "This name or constructor is already defined")); }
        let ce = &mut h.custom_elements;
        ce.by_name.entry(name.clone()).or_default().push(def);
        ce.by_ctor.insert(ctor_obj, (realm, name.clone()));
        if let Some(doc) = h.registry_document(realm) { h.enqueue_defined(doc, &name); }
        Ok(h.custom_elements.when_defined.remove(&(realm, name.clone())))
    });
    let result = cap.and_then(|cap| {
        if let Some(cap) = cap {
            // Settling may run script (a `then` getter on the constructor).
            cap.root(cx);
            cap.settle(cx, Ok(ctor))?;
        }
        drain_reactions(cx)
    });
    cx.root_reset(mark);
    result.map(|_| JsValue::UNDEFINED)
}

fn registry(cx: &mut JsContext, a: &[JsValue], op: &str) -> JsResult<JsValue> {
    let first = crate::js_host::arg(a, 0);
    match op {
        "getName" => with_host(cx, |vm, h| {
            if !vm.is_callable(first) { return Err(vm.type_error("getName takes a constructor")); }
            let realm = vm.current_realm();
            let name = first.as_obj().and_then(|c| h.custom_elements.by_ctor.get(&c)).filter(|(r, _)| *r == realm);
            Ok(name.map_or(JsValue::NULL, |(_, n)| vm.new_string(n)))
        }),
        "upgrade" => {
            with_host(cx, |vm, h| {
                let root = h.node(vm, first, HostClass::Node)?;
                h.enqueue_upgrades(root);
                Ok(())
            })?;
            drain_reactions(cx).map(|_| JsValue::UNDEFINED)
        }
        "get" => {
            let name = cx.to_string(first)?;
            with_host(cx, |vm, h| Ok(h.custom_elements.def(&name, vm.current_realm()).map_or(JsValue::UNDEFINED, |d| JsValue::from_obj(d.ctor))))
        }
        _ => {
            let name = cx.to_string(first)?.to_string();
            let mark = cx.root_mark();
            let key = (cx.vm.current_realm(), name.clone());
            let pending = with_host(cx, |_, h| Ok(h.custom_elements.when_defined.get(&key).copied()))?;
            if let Some(cap) = pending { return Ok(cap.value()); }
            let result = Capability::new(cx).and_then(|cap| {
                let state = with_host(cx, |vm, h| {
                    if !is_valid_custom_element_name(&name) { return Ok(Err(h.dom_exception(vm, "SyntaxError", "Invalid custom element name"))); }
                    if let Some(d) = h.custom_elements.def(&name, key.0) { return Ok(Ok(Some(d.ctor))); }
                    h.custom_elements.when_defined.insert(key, cap);
                    Ok(Ok(None))
                })?;
                match state {
                    Err(e) => cap.settle(cx, Err(e)),
                    Ok(Some(ctor)) => cap.settle(cx, Ok(JsValue::from_obj(ctor))),
                    Ok(None) => Ok(cap.value()),
                }
            });
            cx.root_reset(mark);
            result
        }
    }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let p = h.bootstrap_root_proto("CustomElementRegistry");
    method(vm, p, "define", 2, define);
    method(vm, p, "get", 1, |cx, _, a| registry(cx, a, "get"));
    method(vm, p, "getName", 1, |cx, _, a| registry(cx, a, "getName"));
    method(vm, p, "whenDefined", 1, |cx, _, a| registry(cx, a, "whenDefined"));
    method(vm, p, "upgrade", 1, |cx, _, a| registry(cx, a, "upgrade"));
    for name in ["Document", "ShadowRoot", "Element"] {
        accessor(vm, h.bootstrap_root_proto(name), "customElementRegistry", Some(registry_of), None);
    }
    let obj = h.alloc(vm, HostClass::CustomElementRegistry, 0, vec![]);
    h.custom_elements.registry_obj = obj.as_obj();
    crate::js_host::field(vm, vm.global, "customElements", obj);
}

/// A window kept for another document gets a registry that defines nothing yet.
pub(crate) fn renew_registry(vm: &mut Vm, h: &mut WebHost, window: ObjId) {
    let realm = vm.current_realm();
    let state = &mut h.custom_elements;
    state.by_name.retain(|_, defs| { defs.retain(|d| d.realm != realm); !defs.is_empty() });
    state.by_ctor.retain(|_, d| d.0 != realm);
    state.when_defined.retain(|k, _| k.0 != realm);
    let registry = h.alloc(vm, HostClass::CustomElementRegistry, 0, vec![]);
    crate::js_host::field(vm, window, "customElements", registry);
}

/// `customElementRegistry`: the registry of the window that shows the node's document,
/// `null` for a document without one.
fn registry_of(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::Node)?;
    let doc = h.owner_document(n);
    let registry = if doc == h.page.doc { h.custom_elements.registry_obj } else {
        h.frames.doc_window(doc).and_then(|window| crate::js_host::own(vm, window, "customElements").as_obj())
    };
    Ok(registry.map_or(JsValue::NULL, JsValue::from_obj))
}

impl WebHost {
    fn enqueue_parser_upgrades(&mut self) {
        let h = self;
        // Only a change to the set of undefined custom elements can make a new upgrade due:
        // attribute, text and other tree edits leave the candidates where they were.
        let generation = h.page.dom.custom_element_generation();
        if !h.custom_elements.by_name.is_empty() && h.custom_elements.scanned_generation != Some(generation) {
            h.custom_elements.scanned_generation = Some(generation);
            let queued: HashSet<NodeId> = h.custom_elements.element_reactions.iter()
                .filter_map(|(&n, q)| q.iter().any(|r| matches!(r, ReactionKind::Upgrade(_) | ReactionKind::ParserUpgrade(_))).then_some(n))
                .collect();
            // The windows with definitions: scanning the documents of the others finds nothing.
            let realms: HashSet<RealmId> = h.custom_elements.by_name.values().flatten().map(|d| d.realm).collect();
            for doc in realms.into_iter().filter_map(|realm| h.registry_document(realm)).collect::<Vec<_>>() {
                let candidates = h.page.dom.custom_element_candidates(doc);
                h.custom_elements.scanned_candidates += candidates.len();
                for n in candidates {
                    let Some(realm) = h.upgrade_from(n).filter(|_| !queued.contains(&n)) else { continue };
                    h.custom_elements.enqueue(n, ReactionKind::ParserUpgrade(realm));
                }
            }
        }
    }
}

/// A nested document.write parser must finish constructing its elements before
/// it returns to the calling script or executes another one.
pub(crate) fn written_element_checkpoint(cx: &mut JsContext) -> JsResult<()> {
    let queued = with_host(cx, |_, h| {
        let before = h.custom_elements.current_queue.len();
        h.enqueue_parser_upgrades();
        Ok(h.custom_elements.current_queue.len() > before)
    })?;
    if queued { drain_reactions(cx)?; }
    Ok(())
}

impl PageSession {
    /// After a turn: queues upgrades for connected elements a definition
    /// now covers (the parser made them), then runs the queued reactions and
    /// schedules pending `slotchange` events.
    pub(crate) fn custom_element_checkpoint(&mut self, events: &mut Events) {
        let h = &mut self.host;
        h.enqueue_parser_upgrades();
        let slots = !h.shadow.pending_slotchanges.is_empty() && !h.shadow.slotchange_queued;
        if h.custom_elements.current_queue.is_empty() && h.custom_elements.reassociate.is_empty() && !slots { return; }
        self.run_js_task(events, |cx| {
            drain_reactions(cx)?;
            crate::shadow_js::schedule_slotchange(cx)
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::{PageSession, RuntimeConfig, RuntimeEvent};
    use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};

    fn eval(page: &mut PageSession, source: &str) -> String {
        page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer).into_iter()
            .find_map(|e| match e { RuntimeEvent::Page(PageEvent::EvalResult { value, .. }) => Some(value), _ => None }).unwrap()
    }

    /// 1,200 elements of 50 names, a third of them in shadow trees: each `define` upgrades its own
    /// in tree order, and all of them together look at each element once.
    #[test]
    fn defining_many_names_looks_at_each_candidate_once() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), makepad_web_net::MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: "<main id=m></main>".into() }, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "var log = [], tag = n => 'x-e' + n % 50, make = (n, inner = '') => `<${tag(n)} n=${n}>${inner}</${tag(n)}>`;
            let html = '';
            for (let n = 0; n < 1200; n += 3) html += make(n, `<div n=${n + 1}></div>` + make(n + 2));
            m.innerHTML = html;
            for (const host of m.querySelectorAll('div')) host.attachShadow({ mode: 'open' }).innerHTML = make(+host.getAttribute('n'));
            m.querySelectorAll('*').length"), "1200");
        let scanned = page.host.custom_elements.scanned_candidates;
        assert_eq!(eval(&mut page, "for (let t = 49; t >= 0; t--) customElements.define(tag(t), class extends HTMLElement {
                constructor() { super(); log.push(+this.getAttribute('n')) } });
            const expected = [];
            for (let t = 49; t >= 0; t--) for (let n = t; n < 1200; n += 50) expected.push(n);
            [log.length, log.join() === expected.join()].join()"), "1200,true");
        assert_eq!(page.host.custom_elements.scanned_candidates - scanned, 1200);
        // What comes later, or is moved, is found as well, in the order it has then.
        assert_eq!(eval(&mut page, "log = []; m.innerHTML = '<x-late n=1></x-late><x-late n=2></x-late><x-other n=3></x-other>';
            customElements.define('x-first', class extends HTMLElement {});
            m.append(m.firstChild);
            customElements.define('x-late', class extends HTMLElement { constructor() { super(); log.push(this.getAttribute('n'));
                if (log.length === 1) m.insertAdjacentHTML('beforeend', '<x-other n=4></x-other>') } });
            customElements.define('x-other', class extends HTMLElement { constructor() { super(); log.push(this.getAttribute('n')) } });
            log.join()"), "2,1,3,4");
    }

    /// A host comes before its shadow tree and that before its children; a name that a
    /// constructor defines has its elements upgraded there and then.
    #[test]
    fn upgrades_go_through_the_shadow_tree_first_and_nest() {
        let mut page = PageSession::with_transport(Size::new(300., 200.), RuntimeConfig::default(), makepad_web_net::MockTransport::default());
        page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(),
            html: "<x-a n=a1><x-a n=a3></x-a><x-b n=b2></x-b></x-a><x-a n=a4></x-a>".into() }, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "var log = [];
            document.querySelector('x-a').attachShadow({ mode: 'open' }).innerHTML = '<x-b n=b1></x-b><x-a n=a2></x-a>';
            customElements.define('x-a', class extends HTMLElement { constructor() { super(); log.push(this.getAttribute('n'));
                if (log.length === 1) customElements.define('x-b', class extends HTMLElement { constructor() { super(); log.push(this.getAttribute('n')) } }) } });
            log.join()"), "a1,b1,b2,a2,a3,a4");
    }
}
