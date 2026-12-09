//! Event listeners, event dispatch and mutation records.
//!
//! The DOM stores no callbacks. A listener is an opaque [`ListenerId`] and a
//! mutation observer an opaque [`ObserverId`]; the script runtime maps both to
//! its own function objects. Dispatch is a state machine the runtime drives:
//! [`EventDispatch::next`] names the next listener to call, and the runtime
//! calls it with full access to the [`Dom`] before asking for the one after.

use std::collections::HashMap;

use crate::node::{AttrNamespace, NodeId, ShadowMode};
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
    let closed_root = |n: NodeId| dom.shadow_mode(n) == Some(ShadowMode::Closed);
    let first_root = dom.subtree_root(target);
    // The DOM standard's "get the parent".
    let parent_of = |n: NodeId| {
        if let Some(slot) = dom.assigned_slot(n) {
            return Some(slot);
        }
        match dom.shadow_host(n) {
            Some(_) if !composed && n == first_root => None,
            Some(host) => Some(host),
            None => dom.parent(n),
        }
    };
    let mut path = vec![EventPathStep {
        node: target,
        target,
        related_target: init_related,
        root_of_closed_tree: closed_root(target),
        slot_in_closed_tree: false,
    }];
    let mut current = target;
    let mut slottable = dom.assigned_slot(target).map(|_| target);
    let mut slot_in_closed_tree = false;
    let mut parent = parent_of(target);
    while let Some(p) = parent {
        if slottable.take().is_some() && closed_root(dom.subtree_root(p)) {
            slot_in_closed_tree = true;
        }
        if dom.assigned_slot(p).is_some() {
            slottable = Some(p);
        }
        let step_related = related_target.map(|rt| dom.retarget(rt, p));
        // WHATWG DOM §2.9 step 5.9: when leaving a shadow tree onto a host
        // outside `current`'s shadow-including tree, stop climbing if the
        // retargeted `relatedTarget` equals that host (even if `target == raw_rt`).
        if !dom.is_shadow_including_ancestor(dom.subtree_root(current), p) {
            if step_related == Some(p) {
                break;
            }
            current = p;
        }
        path.push(EventPathStep {
            node: p,
            target: current,
            related_target: step_related,
            root_of_closed_tree: closed_root(p),
            slot_in_closed_tree,
        });
        parent = parent_of(p);
        slot_in_closed_tree = false;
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
    if path.is_empty() {
        return Vec::new();
    }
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
    let mut before = Vec::new();
    let (mut level, mut max_level) = (current_level, current_level);
    for step in path[..current_index].iter().rev() {
        if step.root_of_closed_tree {
            level += 1;
        }
        if level <= max_level {
            before.push(step.node);
        }
        if step.slot_in_closed_tree {
            level -= 1;
            max_level = max_level.min(level);
        }
    }
    let (mut level, mut max_level) = (current_level, current_level);
    let mut out: Vec<NodeId> = before.into_iter().rev().collect();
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
    /// The nodes to visit, in order: node, phase, capture listeners,
    /// retargeted target, and retargeted relatedTarget.
    steps: Vec<(NodeId, EventPhase, bool, NodeId, Option<NodeId>)>,
    step: usize,
    /// The listeners of the node being visited, as they were on arrival.
    snapshot: Vec<Listener>,
    snapshot_pos: usize,
    /// WHATWG DOM §2.9 `clearTargets` flag computed pre-dispatch.
    clear_targets: bool,
    /// Post-dispatch `target` when `clear_targets` is false.
    final_target: Option<NodeId>,
    /// Post-dispatch `relatedTarget` when `clear_targets` is false.
    final_related_target: Option<NodeId>,
}

impl EventDispatch {
    pub fn new(dom: &Dom, target: NodeId, event: &mut Event) -> EventDispatch {
        let path = compute_event_path(dom, target);
        let mut steps = Vec::with_capacity(path.len() * 2 + 1);
        let rt = event.related_target;
        let final_target = path.last().copied();
        if let Some((&last, above)) = path.split_last() {
            for &n in above {
                steps.push((n, EventPhase::Capturing, true, last, rt));
            }
            steps.push((last, EventPhase::AtTarget, true, last, rt));
            steps.push((last, EventPhase::AtTarget, false, last, rt));
            if event.bubbles {
                for &n in above.iter().rev() {
                    steps.push((n, EventPhase::Bubbling, false, last, rt));
                }
            }
            event.target = Some(last);
        }
        EventDispatch {
            steps,
            step: 0,
            snapshot: Vec::new(),
            snapshot_pos: 0,
            clear_targets: false,
            final_target,
            final_related_target: rt,
        }
    }

    /// A dispatch over the shadow-aware path of `target`, which it returns
    /// too, for `composedPath()`. Each node whose path step is retargeted
    /// to itself (the target, a shadow host on the way out) is visited at
    /// target; the rest capture and, when the event bubbles, bubble.
    pub fn new_composed(dom: &Dom, target: NodeId, event: &mut Event) -> (EventDispatch, Vec<EventPathStep>) {
        let raw_related = event.related_target;
        let path = compute_composed_event_path_with_related(dom, target, raw_related, event.composed);
        let mut steps = Vec::with_capacity(path.len() * 2);
        for s in path.iter().rev() {
            let phase = if s.node == s.target { EventPhase::AtTarget } else { EventPhase::Capturing };
            steps.push((s.node, phase, true, s.target, s.related_target));
        }
        for s in &path {
            if s.node == s.target {
                steps.push((s.node, EventPhase::AtTarget, false, s.target, s.related_target));
            } else if event.bubbles {
                steps.push((s.node, EventPhase::Bubbling, false, s.target, s.related_target));
            }
        }
        // WHATWG DOM §2.9 step 9: clear targets if the final shadow-adjusted
        // target (or early-return collision) lives inside a shadow tree.
        let (clear_targets, final_target, final_related_target) = if let Some(last) = path.last() {
            let target_in_shadow = dom.shadow_host(dom.subtree_root(last.target)).is_some();
            let related_in_shadow =
                last.related_target.is_some_and(|rt| dom.shadow_host(dom.subtree_root(rt)).is_some());
            event.target = Some(last.target);
            event.related_target = last.related_target;
            (target_in_shadow || related_in_shadow, Some(last.target), last.related_target)
        } else {
            // Early return (e.g. shadow target/relatedTarget collision): reset targets.
            event.target = None;
            event.related_target = None;
            (true, None, None)
        };
        let dispatch = EventDispatch {
            steps,
            step: 0,
            snapshot: Vec::new(),
            snapshot_pos: 0,
            clear_targets,
            final_target,
            final_related_target,
        };
        (dispatch, path)
    }

    /// The next listener to call, or `None` once the dispatch is over. The
    /// caller runs the listener, which may change the tree, the listeners and
    /// the event's flags, and then calls `next` again.
    pub fn next(&mut self, dom: &mut Dom, event: &mut Event) -> Option<Invocation> {
        event.in_passive_listener = false;
        loop {
            if !event.immediate_propagation_stopped {
                while self.snapshot_pos < self.snapshot.len() {
                    let listener = self.snapshot[self.snapshot_pos].clone();
                    self.snapshot_pos += 1;
                    let (node, phase, _, target, related) = self.steps[self.step - 1];
                    // A listener removed since the snapshot does not run.
                    if !dom.events.has_listener(node, &listener) {
                        continue;
                    }
                    if listener.options.once {
                        dom.events.remove_listener(node, &listener.event_type, listener.id, listener.options.capture);
                    }
                    event.current_target = Some(node);
                    event.phase = phase;
                    event.in_passive_listener = listener.options.passive;
                    event.target = Some(target);
                    event.related_target = related;
                    return Some(Invocation { listener: listener.id, current_target: node, phase, target });
                }
            }
            if self.step >= self.steps.len()
                || event.immediate_propagation_stopped
                || event.propagation_stopped
            {
                self.step = self.steps.len();
                self.snapshot.clear();
                self.snapshot_pos = 0;
                event.current_target = None;
                event.phase = EventPhase::None;
                if self.clear_targets {
                    event.target = None;
                    event.related_target = None;
                } else {
                    event.target = self.final_target;
                    event.related_target = self.final_related_target;
                }
                return None;
            }
            let (node, _, capture, target, related) = self.steps[self.step];
            self.step += 1;
            event.target = Some(target);
            event.related_target = related;
            self.snapshot = dom.events.listeners_for(node, &event.event_type, capture);
            self.snapshot_pos = 0;
        }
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
pub struct MutationRecord {
    pub kind: MutationKind,
    pub target: NodeId,
    pub added_nodes: Vec<NodeId>,
    pub removed_nodes: Vec<NodeId>,
    pub previous_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
    pub attribute_name: Option<String>,
    /// Namespace of the changed attribute when it belongs to a foreign namespace.
    pub attribute_namespace: Option<AttrNamespace>,
    /// Filled by the tree for attribute and character data changes; an
    /// observer receives it only when it asked for old values.
    pub old_value: Option<String>,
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

#[derive(Debug)]
struct Observer {
    id: ObserverId,
    registrations: Vec<(NodeId, MutationObserverInit)>,
    /// Transient registered observers attached on node removal (WHATWG DOM §4.3.2):
    /// `(transient_target, source_registration_target, init)`.
    transient_registrations: Vec<(NodeId, NodeId, MutationObserverInit)>,
    records: Vec<MutationRecord>,
}

/// Listener and observer storage of a [`Dom`].
#[derive(Debug, Default)]
pub(crate) struct EventState {
    listeners: HashMap<NodeId, Vec<Listener>>,
    next_listener_serial: u64,
    /// In the order the observers first registered.
    observers: Vec<Observer>,
}

impl EventState {
    /// True when a mutation has to build a record at all.
    pub(crate) fn has_observers(&self) -> bool {
        self.observers
            .iter()
            .any(|o| !o.registrations.is_empty() || !o.transient_registrations.is_empty())
    }

    fn has_listener(&self, node: NodeId, listener: &Listener) -> bool {
        self.listeners
            .get(&node)
            .is_some_and(|list| list.iter().any(|l| l.serial == listener.serial))
    }

    fn remove_listener(&mut self, node: NodeId, event_type: &str, id: ListenerId, capture: bool) -> bool {
        let Some(list) = self.listeners.get_mut(&node) else {
            return false;
        };
        let Some(pos) = list
            .iter()
            .position(|l| l.id == id && l.options.capture == capture && l.event_type == event_type)
        else {
            return false;
        };
        list.remove(pos);
        if list.is_empty() {
            self.listeners.remove(&node);
        }
        true
    }

    fn listeners_for(&self, node: NodeId, event_type: &str, capture: bool) -> Vec<Listener> {
        match self.listeners.get(&node) {
            Some(list) => list
                .iter()
                .filter(|l| l.options.capture == capture && l.event_type == event_type)
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// Drops everything stored for a node that is being freed.
    pub(crate) fn forget_node(&mut self, node: NodeId) {
        self.listeners.remove(&node);
        for observer in &mut self.observers {
            observer.registrations.retain(|(n, _)| *n != node);
            observer.transient_registrations.retain(|(t, src, _)| *t != node && *src != node);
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

    /// Every listener id stored on a node, for the runtime's GC tracing.
    pub fn listener_ids(&self, node: NodeId) -> Vec<ListenerId> {
        self.events.listeners.get(&node).map(|l| l.iter().map(|l| l.id).collect()).unwrap_or_default()
    }

    /// The nodes that hold at least one listener, for the runtime's GC roots.
    pub fn nodes_with_listeners(&self) -> Vec<NodeId> {
        self.events.listeners.keys().copied().collect()
    }

    /// Starts or replaces an observer's registration on a node.
    pub fn observe(&mut self, observer: ObserverId, target: NodeId, init: MutationObserverInit) {
        if self.node(target).is_none() {
            return;
        }
        let pos = match self.events.observers.iter().position(|o| o.id == observer) {
            Some(pos) => pos,
            None => {
                self.events.observers.push(Observer {
                    id: observer,
                    registrations: Vec::new(),
                    transient_registrations: Vec::new(),
                    records: Vec::new(),
                });
                self.events.observers.len() - 1
            }
        };
        let obs = &mut self.events.observers[pos];
        // WHATWG DOM §4.3.2 observe step 7.1: re-observing removes transient
        // registrations sourced from this target's prior registration.
        obs.transient_registrations.retain(|(_, src, _)| *src != target);
        match obs.registrations.iter_mut().find(|(n, _)| *n == target) {
            Some(existing) => existing.1 = init,
            None => obs.registrations.push((target, init)),
        }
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
            let mut added: Vec<(NodeId, NodeId, MutationObserverInit)> = Vec::new();
            let push_unique = |added: &mut Vec<(NodeId, NodeId, MutationObserverInit)>,
                               existing: &[(NodeId, NodeId, MutationObserverInit)],
                               src: NodeId,
                               init: &MutationObserverInit| {
                if !existing.iter().any(|(t, s, _)| *t == removed && *s == src)
                    && !added.iter().any(|(t, s, _)| *t == removed && *s == src)
                {
                    added.push((removed, src, init.clone()));
                }
            };
            for (node, init) in &observer.registrations {
                if init.subtree && ancestors.contains(node) {
                    push_unique(&mut added, &observer.transient_registrations, *node, init);
                }
            }
            for (t, src, init) in &observer.transient_registrations {
                if init.subtree && ancestors.contains(t) {
                    push_unique(&mut added, &observer.transient_registrations, *src, init);
                }
            }
            observer.transient_registrations.extend(added);
        }
    }

    /// Removes all transient registered observers belonging to `observer`
    /// (WHATWG DOM §4.3.3 "notify mutation observers").
    pub fn clear_transient_observers(&mut self, observer: ObserverId) {
        if let Some(obs) = self.events.observers.iter_mut().find(|o| o.id == observer) {
            obs.transient_registrations.clear();
        }
    }

    /// Removes all transient registered observers across every observer.
    pub fn clear_all_transient_observers(&mut self) {
        for obs in &mut self.events.observers {
            obs.transient_registrations.clear();
        }
    }

    /// Ends all of an observer's registrations and drops its pending records.
    pub fn disconnect_observer(&mut self, observer: ObserverId) {
        self.events.observers.retain(|o| o.id != observer);
    }

    /// Hands out and clears an observer's pending records.
    pub fn take_mutation_records(&mut self, observer: ObserverId) -> Vec<MutationRecord> {
        match self.events.observers.iter_mut().find(|o| o.id == observer) {
            Some(o) => std::mem::take(&mut o.records),
            None => Vec::new(),
        }
    }

    /// The observers that have records waiting, in registration order.
    pub fn observers_with_records(&self) -> Vec<ObserverId> {
        self.events.observers.iter().filter(|o| !o.records.is_empty()).map(|o| o.id).collect()
    }

    /// Queues a record to every observer watching its target. Costs one walk
    /// up from the target per call, and only runs while observers exist.
    pub(crate) fn queue_mutation(&mut self, record: MutationRecord) {
        let ancestors: Vec<NodeId> =
            std::iter::once(record.target).chain(self.ancestors(record.target)).collect();
        for observer in &mut self.events.observers {
            let mut interested = false;
            let mut wants_old = false;
            let regs = observer
                .registrations
                .iter()
                .map(|(n, init)| (*n, init))
                .chain(observer.transient_registrations.iter().map(|(n, _, init)| (*n, init)));
            for (node, init) in regs {
                if node != record.target && !(init.subtree && ancestors.contains(&node)) {
                    continue;
                }
                let matches = match record.kind {
                    MutationKind::ChildList => init.child_list,
                    MutationKind::CharacterData => init.character_data,
                    MutationKind::Attributes => {
                        init.attributes
                            && match (&init.attribute_filter, &record.attribute_name) {
                                (Some(filter), Some(name)) => {
                                    record.attribute_namespace.is_none()
                                        && filter.iter().any(|f| f == name)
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
                let mut record = record.clone();
                if !wants_old {
                    record.old_value = None;
                }
                observer.records.push(record);
            }
        }
    }
}
