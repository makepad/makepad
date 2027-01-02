//! Event listeners, event dispatch and mutation records.
//!
//! The DOM stores no callbacks. A listener is an opaque [`ListenerId`] and a
//! mutation observer an opaque [`ObserverId`]; the script runtime maps both to
//! its own function objects. Dispatch is a state machine the runtime drives:
//! [`EventDispatch::next`] names the next listener to call, and the runtime
//! calls it with full access to the [`Dom`] before asking for the one after.

use makepad_compact_str::CompactStr;
use std::collections::HashMap;

use crate::node::{AttrNamespace, NodeHandle, NodeId, ShadowMode};
use crate::soa::NodeIdHashBuilder;
use crate::tree::Dom;

/// Opaque handle of a listener callback, owned by the script runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ListenerId(pub u64);

/// Opaque handle of a mutation observer, owned by the script runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObserverId(pub u64);

/// The options of `addEventListener`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenerOptions {
    pub capture: bool,
    pub once: bool,
    pub passive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Listener {
    serial: u64,
    event_type: String,
    id: ListenerId,
    options: ListenerOptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventPhase {
    None,
    Capturing,
    AtTarget,
    Bubbling,
}

/// The state of one event during its dispatch.
#[derive(Clone, Debug)]
pub struct Event {
    pub event_type: String,
    pub bubbles: bool,
    pub cancelable: bool,
    /// Crosses shadow boundaries to the hosts' trees (`Event.composed`).
    pub composed: bool,
    pub target: Option<NodeId>,
    /// Secondary event target (`FocusEvent.relatedTarget`, `MouseEvent.relatedTarget`).
    pub related_target: Option<NodeId>,
    pub current_target: Option<NodeId>,
    pub phase: EventPhase,
    propagation_stopped: bool,
    immediate_propagation_stopped: bool,
    default_prevented: bool,
    in_passive_listener: bool,
}

impl Event {
    pub fn new(event_type: &str, bubbles: bool, cancelable: bool) -> Event {
        Event {
            event_type: event_type.to_string(),
            bubbles,
            cancelable,
            composed: false,
            target: None,
            related_target: None,
            current_target: None,
            phase: EventPhase::None,
            propagation_stopped: false,
            immediate_propagation_stopped: false,
            default_prevented: false,
            in_passive_listener: false,
        }
    }

    /// No listener on a later node of the path runs.
    pub fn stop_propagation(&mut self) {
        self.propagation_stopped = true;
    }

    /// No further listener runs at all.
    pub fn stop_immediate_propagation(&mut self) {
        self.propagation_stopped = true;
        self.immediate_propagation_stopped = true;
    }

    /// Cancels the event; ignored when it is not cancelable or the running
    /// listener is passive.
    pub fn prevent_default(&mut self) {
        if self.cancelable && !self.in_passive_listener {
            self.default_prevented = true;
        }
    }

    pub fn default_prevented(&self) -> bool {
        self.default_prevented
    }

    pub fn propagation_stopped(&self) -> bool {
        self.propagation_stopped
    }
}

/// The nodes an event dispatched at `target` passes, from the root of the
/// target's tree down to the target itself.
pub fn compute_event_path(dom: &Dom, target: NodeId) -> Vec<NodeId> {
    if dom.node(target).is_none() {
        return Vec::new();
    }
    let mut path: Vec<NodeId> = std::iter::once(target).chain(dom.ancestors(target)).collect();
    path.reverse();
    path
}

/// One entry of a shadow-aware event path, after the DOM standard's
/// event path structs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventPathStep {
    /// The invocation target: whose listeners run.
    pub node: NodeId,
    /// The event's target while they run, retargeted to this node's tree.
    pub target: NodeId,
    /// The event's `relatedTarget` retargeted against `node`, if any.
    pub related_target: Option<NodeId>,
    /// `node` is a closed shadow root.
    pub root_of_closed_tree: bool,
    /// The path entered `node` from a slottable assigned to a slot in a
    /// closed shadow tree.
    pub slot_in_closed_tree: bool,
}

/// The DOM standard's event path of `target`, from the target to the root:
/// slottables pass through their slots, and a shadow root passes on to its
/// host unless the event is not `composed` and the root is the target's own.
pub fn compute_composed_event_path(dom: &Dom, target: NodeId, composed: bool) -> Vec<EventPathStep> {
    compute_composed_event_path_with_related(dom, target, None, composed)
}

/// Shadow-aware event path with WHATWG DOM §2.9 `relatedTarget` retargeting.
/// Returns an empty path on early return (`retarget(rt, target) == target`
/// when `target != rt`), and stops leaving a shadow root when `target` and
/// `related_target` collapse to the same host outside their shadow tree.
pub fn compute_composed_event_path_with_related(
    dom: &Dom,
    target: NodeId,
    related_target: Option<NodeId>,
    composed: bool,
) -> Vec<EventPathStep> {
    if dom.node(target).is_none() {
        return Vec::new();
    }
    let init_related = related_target.map(|rt| dom.retarget(rt, target));
    if let (Some(raw_rt), Some(ret_rt)) = (related_target, init_related) {
        if target == ret_rt && target != raw_rt {
            return Vec::new();
        }
    }
    let closed = |n| dom.shadow_mode(n) == Some(ShadowMode::Closed);
    let mut path = Vec::new();
    let mut node = target;
    let mut adjusted = target;
    let mut related = init_related;
    let mut slot_in_closed_tree = false;
    loop {
        path.push(EventPathStep {
            node,
            target: adjusted,
            related_target: related,
            root_of_closed_tree: closed(node),
            slot_in_closed_tree,
        });
        slot_in_closed_tree = false;
        // Retargeting can change only when crossing between trees. A slot enters
        // a shadow tree but leaves the slotted target in its original tree.
        if let Some(slot) = dom.assigned_slot(node) {
            slot_in_closed_tree = closed(dom.subtree_root(slot));
            related = related_target.map(|rt| dom.retarget(rt, slot));
            node = slot;
        } else if let Some(host) = dom.shadow_host(node) {
            related = related_target.map(|rt| dom.retarget(rt, host));
            if node == dom.subtree_root(adjusted) {
                if !composed || related == Some(host) { break; }
                adjusted = host;
            }
            node = host;
        } else if let Some(parent) = dom.parent(node) {
            node = parent;
        } else {
            break;
        }
    }
    path
}

/// `Event.composedPath()` while `current_target`'s listeners run: the
/// path's nodes from the target to the root, without those in closed shadow
/// trees `current_target` is not in. `path` is in target-to-root order.
pub fn composed_path_for(path: &[EventPathStep], current_target: Option<NodeId>) -> Vec<NodeId> {
    let Some(current) = current_target else {
        return Vec::new();
    };
    let mut current_index = None;
    let mut current_level = 0i64;
    for (i, step) in path.iter().enumerate().rev() {
        if step.root_of_closed_tree {
            current_level += 1;
        }
        if step.node == current {
            current_index = Some(i);
            break;
        }
        if step.slot_in_closed_tree {
            current_level -= 1;
        }
    }
    let Some(current_index) = current_index else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(path.len());
    let (mut level, mut max_level) = (current_level, current_level);
    for step in path[..current_index].iter().rev() {
        if step.root_of_closed_tree {
            level += 1;
        }
        if level <= max_level {
            out.push(step.node);
        }
        if step.slot_in_closed_tree {
            level -= 1;
            max_level = max_level.min(level);
        }
    }
    let (mut level, mut max_level) = (current_level, current_level);
    out.reverse();
    out.push(current);
    for step in &path[current_index + 1..] {
        if step.slot_in_closed_tree {
            level += 1;
        }
        if level <= max_level {
            out.push(step.node);
        }
        if step.root_of_closed_tree {
            level -= 1;
            max_level = max_level.min(level);
        }
    }
    out
}

/// One listener call the runtime has to make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub listener: ListenerId,
    pub current_target: NodeId,
    pub phase: EventPhase,
    /// The event's target for this call, retargeted for shadow trees.
    pub target: NodeId,
}

/// A running dispatch: capture from the root to the target's parent, the
/// target itself (capturing listeners, then the others), then bubbling back
/// to the root when the event bubbles.
#[derive(Debug)]
pub struct EventDispatch {
    path: Vec<EventPathStep>,
    /// Capture walks the path backwards, then target and bubble walk it forwards.
    step: usize,
    bubbles: bool,
    /// Position and registration serial on entry to the current node and phase.
    snapshot: Vec<(usize, u64)>,
    final_targets: (Option<NodeId>, Option<NodeId>),
}

impl EventDispatch {
    pub fn new(dom: &Dom, target: NodeId, event: &mut Event) -> EventDispatch {
        let related_target = event.related_target;
        let mut path = Vec::new();
        if dom.node(target).is_some() {
            event.target = Some(target);
            path.extend(std::iter::once(target).chain(dom.ancestors(target)).map(|node| EventPathStep {
                node, target, related_target, root_of_closed_tree: false, slot_in_closed_tree: false,
            }));
        }
        let final_targets = (path.first().map(|s| s.node), related_target);
        Self { path, step: 0, bubbles: event.bubbles, snapshot: Vec::new(), final_targets }
    }

    /// The shadow-aware dispatch and an independent path for callers that retain it.
    pub fn new_composed(dom: &Dom, target: NodeId, event: &mut Event) -> (EventDispatch, Vec<EventPathStep>) {
        let dispatch = Self::composed(dom, target, event);
        let path = dispatch.path.clone();
        (dispatch, path)
    }

    /// A target or shadow host retargeted to itself gets both at-target phases,
    /// even when the event does not bubble.
    pub fn composed(dom: &Dom, target: NodeId, event: &mut Event) -> Self {
        let path = compute_composed_event_path_with_related(dom, target, event.related_target, event.composed);
        event.target = path.last().map(|s| s.target);
        event.related_target = path.last().and_then(|s| s.related_target);
        // WHATWG DOM §2.9 clearTargets is decided before any listener runs.
        let in_shadow = |n| dom.shadow_host(dom.subtree_root(n)).is_some();
        let final_targets = if event.target.is_some_and(in_shadow) || event.related_target.is_some_and(in_shadow) {
            (None, None)
        } else {
            (event.target, event.related_target)
        };
        Self { path, step: 0, bubbles: event.bubbles, snapshot: Vec::new(), final_targets }
    }

    /// The frozen path for `composedPath()`, in target-to-root order.
    pub fn path(&self) -> &[EventPathStep] {
        &self.path
    }

    /// The next listener to call, or `None` once the dispatch is over. The
    /// caller runs the listener, which may change the tree, the listeners and
    /// the event's flags, and then calls `next` again.
    pub fn next(&mut self, dom: &mut Dom, event: &mut Event) -> Option<Invocation> {
        event.in_passive_listener = false;
        let len = self.path.len();
        while self.step < 2 * len && !event.immediate_propagation_stopped {
            let capture = self.step < len;
            let index = if capture { len - 1 - self.step } else { self.step - len };
            let step = self.path[index];
            let at_target = step.node == step.target;
            if self.snapshot.is_empty() {
                if event.propagation_stopped { break; }
                if capture || at_target || self.bubbles {
                    if let Some(list) = dom.events.listeners.get(&step.node) {
                        self.snapshot.extend(list.iter().enumerate().rev()
                            .filter(|(_, l)| l.options.capture == capture && l.event_type == event.event_type)
                            .map(|(i, l)| (i, l.serial)));
                    }
                }
            }
            let pending = self.snapshot.pop();
            if self.snapshot.is_empty() { self.step += 1; }
            let Some((index, serial)) = pending else { continue };
            let Some((listener, options)) = dom.events.listener_for_call(step.node, index, serial) else { continue };
            let phase = if at_target { EventPhase::AtTarget } else if capture { EventPhase::Capturing } else { EventPhase::Bubbling };
            event.current_target = Some(step.node);
            event.phase = phase;
            event.in_passive_listener = options.passive;
            event.target = Some(step.target);
            event.related_target = step.related_target;
            return Some(Invocation { listener, current_target: step.node, phase, target: step.target });
        }
        self.step = 2 * len;
        event.current_target = None;
        event.phase = EventPhase::None;
        (event.target, event.related_target) = self.final_targets;
        None
    }
}

/// Runs a whole dispatch, calling `invoke` for each listener. Returns `true`
/// unless the event was canceled.
pub fn dispatch_event(
    dom: &mut Dom,
    target: NodeId,
    event: &mut Event,
    mut invoke: impl FnMut(&mut Dom, &mut Event, Invocation),
) -> bool {
    let mut dispatch = EventDispatch::new(dom, target, event);
    while let Some(invocation) = dispatch.next(dom, event) {
        invoke(dom, event, invocation);
    }
    !event.default_prevented()
}

/// What a mutation observer watches on one node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MutationObserverInit {
    pub child_list: bool,
    pub attributes: bool,
    pub character_data: bool,
    pub subtree: bool,
    pub attribute_old_value: bool,
    pub character_data_old_value: bool,
    /// Attribute names to report; `None` reports every attribute.
    pub attribute_filter: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationKind {
    ChildList,
    Attributes,
    CharacterData,
}

/// One recorded mutation, after the DOM standard's `MutationRecord`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationRecord<N = NodeId> {
    pub kind: MutationKind,
    pub target: N,
    pub added_nodes: Vec<N>,
    pub removed_nodes: Vec<N>,
    pub previous_sibling: Option<N>,
    pub next_sibling: Option<N>,
    pub attribute_name: Option<CompactStr>,
    /// Namespace of the changed attribute when it belongs to a foreign namespace.
    pub attribute_namespace: Option<AttrNamespace>,
    /// Filled by the tree for attribute and character data changes; an
    /// observer receives it only when it asked for old values.
    pub old_value: Option<CompactStr>,
}

impl MutationRecord {
    pub(crate) fn new(kind: MutationKind, target: NodeId) -> MutationRecord {
        MutationRecord {
            kind,
            target,
            added_nodes: Vec::new(),
            removed_nodes: Vec::new(),
            previous_sibling: None,
            next_sibling: None,
            attribute_name: None,
            attribute_namespace: None,
            old_value: None,
        }
    }
}

impl<N: Copy> MutationRecord<N> {
    /// A queued record must never name the next occupant of a freed slot.
    fn map_nodes<T>(&self, mut map: impl FnMut(N) -> Option<T>, wants_old: bool) -> Option<MutationRecord<T>> {
        Some(MutationRecord {
            kind: self.kind,
            target: map(self.target)?,
            added_nodes: self.added_nodes.iter().copied().filter_map(&mut map).collect(),
            removed_nodes: self.removed_nodes.iter().copied().filter_map(&mut map).collect(),
            previous_sibling: self.previous_sibling.and_then(&mut map),
            next_sibling: self.next_sibling.and_then(map),
            attribute_name: self.attribute_name.clone(),
            attribute_namespace: self.attribute_namespace,
            old_value: if wants_old { self.old_value.clone() } else { None },
        })
    }
}

#[derive(Debug)]
struct Observer {
    id: ObserverId,
    serial: u64,
    registrations: HashMap<NodeId, MutationObserverInit, NodeIdHashBuilder>,
    /// Removed subtree root -> source registrations. Removing a sibling
    /// only looks up the old parent's ancestors, never the earlier siblings.
    transient: HashMap<NodeId, Vec<NodeId>, NodeIdHashBuilder>,
    records: Vec<MutationRecord<NodeHandle>>,
}

impl Observer {
    fn pending(&self) -> bool {
        !self.records.is_empty() || !self.transient.is_empty()
    }

    fn remove_source(&mut self, source: NodeId) {
        self.transient.retain(|_, sources| {
            sources.retain(|&s| s != source);
            !sources.is_empty()
        });
    }

    fn sources(&self, node: NodeId) -> impl Iterator<Item = (NodeId, &MutationObserverInit)> {
        std::iter::once(node).chain(self.transient.get(&node).into_iter().flatten().copied())
            .filter_map(|src| Some((src, self.registrations.get(&src)?)))
    }
}

/// Listener and observer storage of a [`Dom`].
#[derive(Debug, Default)]
pub(crate) struct EventState {
    listeners: HashMap<NodeId, Vec<Listener>, NodeIdHashBuilder>,
    next_listener_serial: u64,
    /// Sorted by id for lookups during delivery. Registration order is kept by serial.
    observers: Vec<Observer>,
    next_observer_serial: u64,
}

impl EventState {
    fn observer_index(&self, id: ObserverId) -> Result<usize, usize> {
        self.observers.binary_search_by_key(&id, |o| o.id)
    }

    /// True when a mutation has to build a record at all.
    pub(crate) fn has_observers(&self) -> bool {
        self.observers
            .iter()
            .any(|o| !o.registrations.is_empty())
    }

    fn listener_for_call(&mut self, node: NodeId, index: usize, serial: u64) -> Option<(ListenerId, ListenerOptions)> {
        let list = self.listeners.get(&node)?;
        // Usually the position is unchanged. Earlier removals can shift a live
        // listener left. A remove and re-add never keeps the original serial.
        let pos = if list.get(index).is_some_and(|l| l.serial == serial) {
            index
        } else {
            list.iter().position(|l| l.serial == serial)?
        };
        let (id, options) = (list[pos].id, list[pos].options);
        if options.once { self.remove_at(node, pos); }
        Some((id, options))
    }

    fn remove_listener(&mut self, node: NodeId, event_type: &str, id: ListenerId, capture: bool) -> bool {
        let Some(list) = self.listeners.get(&node) else { return false };
        let Some(pos) = list.iter().position(|l| l.id == id && l.options.capture == capture && l.event_type == event_type)
        else { return false };
        self.remove_at(node, pos);
        true
    }

    fn remove_at(&mut self, node: NodeId, pos: usize) {
        let list = self.listeners.get_mut(&node).unwrap();
        list.remove(pos);
        if list.is_empty() { self.listeners.remove(&node); }
    }

    /// Drops everything stored for a node that is being freed.
    pub(crate) fn forget_node(&mut self, node: NodeId) {
        self.listeners.remove(&node);
        for observer in &mut self.observers {
            observer.transient.remove(&node);
            if observer.registrations.remove(&node).is_some() { observer.remove_source(node); }
        }
    }
}

impl Dom {
    /// Adds a listener. Returns `false` when the node already has this
    /// callback for the same type and capture flag, as the DOM standard says.
    pub fn add_event_listener(
        &mut self,
        node: NodeId,
        event_type: &str,
        listener: ListenerId,
        options: ListenerOptions,
    ) -> bool {
        if self.node(node).is_none() {
            return false;
        }
        let serial = self.events.next_listener_serial;
        self.events.next_listener_serial = serial.wrapping_add(1);
        let list = self.events.listeners.entry(node).or_default();
        if list
            .iter()
            .any(|l| l.id == listener && l.options.capture == options.capture && l.event_type == event_type)
        {
            return false;
        }
        list.push(Listener { serial, event_type: event_type.to_string(), id: listener, options });
        true
    }

    /// Removes a listener; returns whether there was one.
    pub fn remove_event_listener(
        &mut self,
        node: NodeId,
        event_type: &str,
        listener: ListenerId,
        capture: bool,
    ) -> bool {
        self.events.remove_listener(node, event_type, listener, capture)
    }

    /// Whether a node has a listener for this type in either phase.
    pub fn has_event_listener(&self, node: NodeId, event_type: &str) -> bool {
        self.events.listeners.get(&node).is_some_and(|list| list.iter().any(|l| l.event_type == event_type))
    }

    /// Every listener id stored on a node, for the runtime's GC tracing.
    pub fn listener_ids(&self, node: NodeId) -> Vec<ListenerId> {
        self.iter_listener_ids(node).collect()
    }

    /// The registered listeners in order, while the caller cannot run script.
    pub fn iter_listener_ids(&self, node: NodeId) -> impl Iterator<Item = ListenerId> + Clone + '_ {
        self.events.listeners.get(&node).into_iter().flatten().map(|l| l.id)
    }

    /// The nodes that hold at least one listener, for the runtime's GC roots.
    pub fn nodes_with_listeners(&self) -> Vec<NodeId> {
        self.events.listeners.keys().copied().collect()
    }

    /// The listener roots of a document, including its shadow trees and
    /// template contents. Check each node once, without copying its list.
    pub fn listeners_in_document(&self, doc: NodeId) -> impl Iterator<Item = ListenerId> + '_ {
        self.events.listeners.iter().filter(move |&(&n, _)| self.is_in_document(doc, n))
            .flat_map(|(_, list)| list.iter().map(|l| l.id))
    }

    /// Starts or replaces an observer's registration on a node.
    pub fn observe(&mut self, observer: ObserverId, target: NodeId, init: MutationObserverInit) {
        if self.node(target).is_none() {
            return;
        }
        let pos = match self.events.observer_index(observer) {
            Ok(pos) => pos,
            Err(pos) => {
                self.events.observers.insert(pos, Observer {
                    id: observer,
                    serial: self.events.next_observer_serial,
                    registrations: HashMap::default(),
                    transient: HashMap::default(),
                    records: Vec::new(),
                });
                self.events.next_observer_serial = self.events.next_observer_serial.wrapping_add(1);
                pos
            }
        };
        let obs = &mut self.events.observers[pos];
        // WHATWG DOM §4.3.2 observe step 7.1: re-observing removes transient
        // registrations sourced from this target's prior registration.
        if obs.registrations.insert(target, init).is_some() { obs.remove_source(target); }
    }

    /// Attaches transient registered observers to `removed` for every observer
    /// watching `old_parent` (or its ancestors) with `subtree: true`
    /// (WHATWG DOM §4.3.2 remove step 10). Callers that invoke this must call
    /// [`Self::clear_transient_observers`] after delivering each observer's records.
    pub fn attach_transient_observers(&mut self, removed: NodeId, old_parent: NodeId) {
        if !self.events.has_observers() {
            return;
        }
        let ancestors: Vec<NodeId> =
            std::iter::once(old_parent).chain(self.ancestors(old_parent)).collect();
        for observer in &mut self.events.observers {
            let mut sources = Vec::new();
            for &ancestor in &ancestors {
                for (src, init) in observer.sources(ancestor) {
                    if init.subtree && !sources.contains(&src) { sources.push(src); }
                }
            }
            if sources.is_empty() { continue; }
            let existing = observer.transient.entry(removed).or_default();
            for src in sources {
                if !existing.contains(&src) { existing.push(src); }
            }
        }
    }

    /// Removes all transient registered observers belonging to `observer`
    /// (WHATWG DOM §4.3.3 "notify mutation observers").
    pub fn clear_transient_observers(&mut self, observer: ObserverId) {
        if let Ok(index) = self.events.observer_index(observer) {
            self.events.observers[index].transient.clear();
        }
    }

    /// Removes all transient registered observers across every observer.
    pub fn clear_all_transient_observers(&mut self) {
        for obs in &mut self.events.observers {
            obs.transient.clear();
        }
    }

    /// Ends all of an observer's registrations and drops its pending records.
    pub fn disconnect_observer(&mut self, observer: ObserverId) {
        if let Ok(index) = self.events.observer_index(observer) {
            self.events.observers.remove(index);
        }
    }

    /// Hands out and clears an observer's pending records.
    pub fn take_mutation_records(&mut self, observer: ObserverId) -> Vec<MutationRecord> {
        let Ok(index) = self.events.observer_index(observer) else { return Vec::new() };
        std::mem::take(&mut self.events.observers[index].records).into_iter()
            .filter_map(|record| record.map_nodes(|handle| self.resolve(handle), true)).collect()
    }

    /// A removed subtree can have transient registrations even without a childList record.
    pub fn has_pending_mutations(&self) -> bool {
        self.events.observers.iter().any(Observer::pending)
    }

    /// Does this observer have records or transient registrations awaiting delivery?
    pub fn observer_pending(&self, id: ObserverId) -> bool {
        self.events.observer_index(id).is_ok_and(|i| self.events.observers[i].pending())
    }

    /// The observers that have records waiting, in registration order.
    pub fn observers_with_records(&self) -> Vec<ObserverId> {
        let mut pending: Vec<_> = self.events.observers.iter().filter(|o| !o.records.is_empty()).collect();
        pending.sort_unstable_by_key(|o| o.serial);
        pending.into_iter().map(|o| o.id).collect()
    }

    /// Queues a record to every observer watching its target. Costs one walk
    /// up from the target per call, and only runs while observers exist.
    /// Character data is queued before editing, with the old text still in the node.
    pub(crate) fn queue_mutation(&mut self, record: MutationRecord) {
        let ancestors: Vec<NodeId> =
            std::iter::once(record.target).chain(self.ancestors(record.target)).collect();
        for i in 0..self.events.observers.len() {
            let observer = &self.events.observers[i];
            let mut interested = false;
            let mut wants_old = false;
            for (node, init) in ancestors.iter().flat_map(|&node| observer.sources(node).map(move |(_, init)| (node, init))) {
                if node != record.target && !init.subtree { continue; }
                let matches = match record.kind {
                    MutationKind::ChildList => init.child_list,
                    MutationKind::CharacterData => init.character_data,
                    MutationKind::Attributes => {
                        init.attributes
                            && match (&init.attribute_filter, &record.attribute_name) {
                                (Some(filter), Some(name)) => {
                                    record.attribute_namespace.is_none()
                                        && filter.iter().any(|f| name == f)
                                }
                                _ => true,
                            }
                    }
                };
                if !matches {
                    continue;
                }
                interested = true;
                wants_old |= match record.kind {
                    MutationKind::Attributes => init.attribute_old_value,
                    MutationKind::CharacterData => init.character_data_old_value,
                    MutationKind::ChildList => false,
                };
            }
            if interested {
                if let Some(mut pending) = record.map_nodes(|id| self.handle(id), wants_old) {
                    if wants_old && record.kind == MutationKind::CharacterData {
                        pending.old_value = self.character_data(record.target).map(CompactStr::from);
                    }
                    self.events.observers[i].records.push(pending);
                }
            }
        }
    }
}

#[test]
fn pending_observers_keep_registration_order_and_transient_state() {
    let (mut dom, doc) = crate::HtmlParser::parse_document("<div id=a><span id=b></span></div>");
    let a = dom.get_element_by_id(doc, "a").unwrap();
    let b = dom.get_element_by_id(doc, "b").unwrap();
    let [first, second] = [ObserverId(8), ObserverId(3)];
    let opts = MutationObserverInit { attributes: true, subtree: true, ..Default::default() };
    dom.observe(first, a, opts.clone());
    dom.observe(second, a, opts.clone());
    dom.detach_with_transient(b);
    assert!(dom.observers_with_records().is_empty());
    assert!(dom.observer_pending(first) && dom.observer_pending(second));
    dom.set_attr(b, "class", "x");
    assert_eq!(dom.observers_with_records(), [first, second]);
    assert_eq!(dom.take_mutation_records(first).len(), 1);
    assert!(dom.observer_pending(first));
    dom.observe(first, a, opts.clone());
    assert!(!dom.observer_pending(first));
    dom.disconnect_observer(second);
    assert!(!dom.has_pending_mutations());
    dom.observe(second, a, opts);
    dom.set_attr(a, "class", "y");
    assert_eq!(dom.observers_with_records(), [first, second]);
}
