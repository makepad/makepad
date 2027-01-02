#![forbid(unsafe_code)]
//! What the pointer and the keyboard do to a page: hover and cursor, links,
//! labels, form controls, form submission and scrolling.
//!
//! Cost: a pointer or wheel event is one hit test (one walk of the laid-out
//! tree). It restyles only when the page has rules for the state that changed,
//! and a scroll marks nothing but the paint dirty.

use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::fetch_worker::NavFetchJob;
use crate::js_host::WebHost;
use crate::session::{console, page_event, Events, Intent, PageSession};
use crate::tree_build::{list_box::is_list_box, control_value, is_range, range_params, layout_id, dom_node, input_type, is_text_control, options, selected_option};
use crate::RuntimeEvent;
use crate::site_wire::WheelAct;
use crate::form_entries::{self, form_entries, submission_charset, EntryList};
use crate::page::PendingFormSubmit;
use crate::form_build::{replace_selection, select_text, show_control, text_selection};
use crate::pseudo_element_js::PseudoKind;
use crate::editable::byte_at16;
use crate::events_js::EventInit;
use makepad_js::{error::JsResult, JsContext};
use makepad_web_css::FastSet;
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId, PseudoState};
use makepad_web_net::Url;
use makepad_web_types::{input::WHEEL_TRANSACTION_MS, CursorKind, PageCommand, PageEvent, Point, TextMeasurer, WebInputEvent};
use crate::frame_input::{DeepHit, NavTarget};
use crate::tree_build::carousel;
use std::collections::HashSet;
#[path = "interaction_hit.rs"]
mod interaction_hit;
#[path = "interaction_keys.rs"]
mod keys;
pub(crate) use keys::access_key;
#[path = "carousel_active.rs"]
pub(crate) mod carousel_active;
#[path = "resizer.rs"]
mod resizer;

const TRANSIENT_ACTIVATION_MS: f64 = 5000.0;

/// A run of wheel events with the pointer at rest: all go to the element the first one met,
/// whatever scrolling brings under the pointer.
pub(crate) struct WheelTransaction {
    pub(crate) target: NodeId,
    pub(crate) at: Point,
    pub(crate) observed: bool,
    /// What the wheels the site was asked about started over: their steps scroll it, whatever
    /// they bring under the pointer.
    hit: Option<DeepHit>,
    /// Direct runtime input expires on the page clock. A continuation
    /// classified by the UI has already passed the time check.
    last_ms: Option<f64>,
}

impl crate::site_wire::WheelDispatch {
    pub(crate) fn deliver<T>(self, s: &mut PageSession, run: impl FnOnce(&mut PageSession) -> T) -> T {
        if self != Self::Start && !self.is_chained() {
            if let Some(w) = &mut s.host.input.wheel_transaction { w.last_ms = None; }
            return run(s);
        }
        let held = s.host.input.wheel_transaction.take();
        if self == Self::Start { return run(s); }
        // A child's remainder is hit-tested independently. Its delayed
        // arrival must not claim or end a physical wheel transaction.
        let document = (s.document, s.host.document_incarnation());
        let result = run(s);
        if document == (s.document, s.host.document_incarnation()) {
            s.host.input.wheel_transaction = held;
        }
        result
    }
}

#[derive(Default)]
pub(crate) struct InputState {
    pub focus: Option<NodeId>,
    /// Elements whose `PseudoState::FOCUS_WITHIN` bit is currently set (for O(1) `:focus-within`).
    pub focus_within: Vec<NodeId>,
    /// Sequential navigation position after following a marker (node, include this node).
    pub focus_nav_start: Option<(NodeId, bool)>,
    /// True during a user input that can activate a navigation.
    pub user_activation: bool,
    activated: bool,
    pub transient_activation_at_ms: Option<f64>,
    /// The caret in the focused text field, in `char`s.
    pub caret: usize,
    /// The elements under the pointer, innermost first.
    pub(crate) hover: Vec<NodeId>,
    active: Vec<NodeId>,
    pressed: Option<NodeId>,
    /// The pseudo-element, and its element, under the pointer at its last hit test and at the
    /// last press.
    pointer_pseudo: Option<(NodeId, PseudoKind)>,
    pressed_pseudo: Option<(NodeId, PseudoKind)>,
    last_pointer: Option<Point>,
    movement: Point,
    pub buttons: u16,
    /// Capture requested by script, applied before the next pointer event.
    pub capture: Option<NodeId>,
    active_capture: Option<NodeId>,
    suppress_mouse: bool,
    dragging_range: Option<(NodeId,String)>,
    resizing: Option<resizer::Resizing>,
    cursor: CursorKind,
    pub hovered_url: Option<String>,
    pub(crate) wheel_remainder: Point,
    pub(crate) wheel_transaction: Option<WheelTransaction>,
    /// The frame under the pointer and the pointer in that frame's viewport.
    pub pointer_frame: Option<(NodeId, Point)>,
    /// A canceled `keydown`/`keypress` eats the text input that follows it.
    suppress_text: bool,
    /// A Return handled by a textarea can also arrive as a platform newline.
    suppress_newline: bool,
    /// An activated `<a download>`: the URL it asked for and the file name it suggested.
    pub download_hint: Option<(String, String)>,
    /// The document under the pointer, and the one the last press landed in: with no
    /// focused element, keys go to the document the user clicked into (a frame's, say).
    pub pointer_doc: Option<NodeId>,
    pub key_doc: Option<NodeId>,
    /// The boxes around the last press that scroll, innermost first: what keys scroll then.
    key_scrollers: Vec<NodeId>,
    /// True while the host reports a continuous scroll gesture (a trackpad pan, its
    /// momentum): wheel ticks then latch `hover_deferred` instead of updating `:hover`
    /// and the hovered link, which the gesture's end or the next pointer event does once.
    pub(crate) scroll_gesture_active: bool,
    pub(crate) hover_deferred: bool,
    /// CSS Overflow 5 carousel pseudo-elements: active markers, buttons, ids (`carousel_active.rs`).
    pub carousel: carousel_active::CarouselState,
}

impl InputState {
    /// Where the pointer was last seen, in the viewport.
    pub(crate) fn last_pointer(&self) -> Option<Point> {
        self.last_pointer
    }

    pub fn record_activation(&mut self, now_ms: f64) {
        self.transient_activation_at_ms = Some(now_ms);
        self.activated = true;
    }

    /// Whether the user ever acted on this page.
    pub(crate) fn has_been_activated(&self) -> bool { self.activated }

    pub fn has_transient_activation(&self, now_ms: f64) -> bool {
        self.transient_activation_at_ms.is_some_and(|at| now_ms >= at && now_ms - at <= TRANSIENT_ACTIVATION_MS)
    }

    pub fn consume_transient_activation(&mut self) {
        self.transient_activation_at_ms = None;
    }

    pub fn forget(&mut self, freed: &FastSet<NodeId>) {
        self.hover.retain(|n| !freed.contains(n));
        self.active.retain(|n| !freed.contains(n));
        self.focus = self.focus.filter(|n| !freed.contains(n));
        self.focus_nav_start = self.focus_nav_start.filter(|(n, _)| !freed.contains(n));
        self.pressed = self.pressed.filter(|n| !freed.contains(n));
        for at in [&mut self.pointer_pseudo, &mut self.pressed_pseudo] { *at = at.filter(|(n, _)| !freed.contains(n)); }
        self.capture = self.capture.filter(|n| !freed.contains(n));
        self.active_capture = self.active_capture.filter(|n| !freed.contains(n));
        self.dragging_range = self.dragging_range.take().filter(|(n,_)| !freed.contains(n));
        self.resizing = self.resizing.filter(|r| !freed.contains(&r.node));
        self.pointer_frame = self.pointer_frame.filter(|(n, _)| !freed.contains(n));
        self.pointer_doc = self.pointer_doc.filter(|n| !freed.contains(n));
        self.key_doc = self.key_doc.filter(|n| !freed.contains(n));
        self.key_scrollers.retain(|n| !freed.contains(n));
        self.carousel.forget(freed);
    }
    /// Forgets everything about the old document and tells the host.
    pub fn reset(&mut self, events: &mut Events) {
        let old = std::mem::take(self);
        if old.hovered_url.is_some() {
            events.push(RuntimeEvent::HoverUrlChanged(None));
        }
        if old.cursor != CursorKind::Default {
            page_event(events, PageEvent::CursorChanged(CursorKind::Default));
        }
    }
}

/// The interactive pseudo-classes whose changes restyle only what reads them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrackedPseudo {
    Hover,
    Active,
    Focus,
    FocusWithin,
}

/// `node` is about to move: it and what it holds leave `:hover` until the
/// pointer is next followed.
pub(crate) fn unhover_subtree(host: &mut WebHost, node: NodeId) {
    let dom = &mut host.page.dom;
    host.input.hover.retain(|&n| {
        let moving = dom.is_shadow_including_ancestor(node, n);
        if moving { dom.set_pseudo_state_direct(n, PseudoState::HOVER, false); }
        !moving
    });
}

/// All element nodes in `node`'s ancestor chain, crossing assigned `<slot>`s and shadow
/// host boundaries, matching `:focus-within` membership.
pub(crate) fn focus_within_chain(dom: &Dom, node: NodeId) -> Vec<NodeId> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if !visited.insert(n) {
            continue;
        }
        if dom.element_data(n).is_some() {
            chain.push(n);
        }
        if let Some(slot) = dom.assigned_slot(n) {
            stack.push(slot);
        }
        if let Some(p) = dom.parent(n).or_else(|| dom.shadow_host(n)) {
            stack.push(p);
        }
    }
    chain
}

/// Takes the focus from the element that has it, which is returned: it stops matching `:focus`,
/// and what is around it `:focus-within`.
pub(crate) fn clear_focus(host: &mut WebHost) -> Option<NodeId> {
    let old = host.input.focus.take()?;
    let dom = &mut host.page.dom;
    dom.set_focus_within_tracked(true);
    dom.set_pseudo_state_direct(old, PseudoState::FOCUS, false);
    dom.set_pseudo_state_direct(old, PseudoState::FOCUS_VISIBLE, false);
    let within = std::mem::take(&mut host.input.focus_within);
    for &n in &within { dom.set_pseudo_state_direct(n, PseudoState::FOCUS_WITHIN, false); }
    state_changed(host, &[(TrackedPseudo::Focus, &[old]), (TrackedPseudo::FocusWithin, &within)]);
    crate::form_build::show_control(host, old);
    Some(old)
}

/// Gives `new` the focus nothing has: it starts matching `:focus`, and its ancestors (crossing
/// slots and shadow boundaries) `:focus-within`.
pub(crate) fn give_focus(host: &mut WebHost, new: NodeId) {
    // Focus taken with a button down came from the pointer; script focus after it shows no ring
    // either, until a key is pressed.
    if host.input.buttons != 0 {
        host.focus_ring = false;
    }
    host.input.focus = Some(new);
    host.input.key_doc = Some(host.owner_document(new));
    host.input.caret = 0;
    let within = focus_within_chain(&host.page.dom, new);
    let dom = &mut host.page.dom;
    dom.set_focus_within_tracked(true);
    dom.set_pseudo_state_direct(new, PseudoState::FOCUS, true);
    dom.set_pseudo_state_direct(new, PseudoState::FOCUS_VISIBLE, host.focus_ring);
    for &n in &within { dom.set_pseudo_state_direct(n, PseudoState::FOCUS_WITHIN, true); }
    host.input.focus_within.clone_from(&within);
    if host.page.dom.element_data(new).is_some_and(crate::tree_build::is_text_control) {
        crate::form_build::focus_text(host, new);
    }
    state_changed(host, &[(TrackedPseudo::Focus, &[new]), (TrackedPseudo::FocusWithin, &within)]);
    crate::form_build::show_control(host, new);
}

/// Keyboard use: the focused element starts matching `:focus-visible`, as does later script focus.
pub(crate) fn show_focus_ring(host: &mut WebHost) {
    host.focus_ring = true;
    let Some(focused) = host.input.focus else { return };
    if host.page.dom.set_pseudo_state_direct(focused, PseudoState::FOCUS_VISIBLE, true) {
        state_changed(host, &[(TrackedPseudo::Focus, &[focused])]);
    }
}

/// Recomputes cached `FOCUS_WITHIN` bits for the currently focused element (if any) after a
/// DOM/shadow tree or slot-assignment change. The caller restyles the document in view in full;
/// another one restyles what reads them. No-op when the live chain already matches.
pub(crate) fn refresh_focus_within(host: &mut WebHost) {
    let new_chain = match host.input.focus {
        Some(focused) if host.is_in_active_doc(focused) => {
            focus_within_chain(&host.page.dom, focused)
        }
        _ => Vec::new(),
    };
    if new_chain == host.input.focus_within {
        return;
    }
    let prev = std::mem::replace(&mut host.input.focus_within, new_chain);
    let (dom, chain) = (&mut host.page.dom, &host.input.focus_within);
    let mut changed: Vec<NodeId> = prev.iter().copied().filter(|n| !chain.contains(n)).collect();
    for &n in &changed { dom.set_pseudo_state_direct(n, PseudoState::FOCUS_WITHIN, false); }
    for &n in chain.iter().filter(|n| !prev.contains(n)) {
        dom.set_pseudo_state_direct(n, PseudoState::FOCUS_WITHIN, true);
        changed.push(n);
    }
    changed.retain(|&n| dom.composed_root(n) != host.page.doc);
    // While a frame's document is in view the focus is in it, and so is all that changed.
    if host.frame_view.is_some() { return; }
    state_changed(host, &[(TrackedPseudo::FocusWithin, &changed)]);
}

/// True when the cached `FOCUS_WITHIN` chain no longer matches the focused node's live ancestry
/// (e.g. after detaching the focused element, moving a shadow host, or changing slot assignment).
pub(crate) fn focus_within_is_stale(host: &WebHost) -> bool {
    let Some(focused) = host.input.focus else {
        return host.frame_view.is_none() && !host.input.focus_within.is_empty();
    };
    let doc = host.page.dom.composed_root(focused);
    if doc != host.page.doc {
        // Its own document's restyle sees to it, or the page's when it is in none.
        return host.frame_view.is_none() && !host.is_active_doc(doc);
    }
    focus_within_chain(&host.page.dom, focused) != host.input.focus_within
}

/// Restyles what reads the interactive states that changed on the given elements, in each
/// document by its own rules; a document where that cannot be told restyles in full.
pub(crate) fn state_changed(host: &mut WebHost, changes: &[(TrackedPseudo, &[NodeId])]) {
    let mut docs: Vec<(NodeId, [Vec<NodeId>; 4])> = Vec::new();
    for &(kind, nodes) in changes {
        for &n in nodes {
            let doc = host.page.dom.composed_root(n);
            let at = docs.iter().position(|d| d.0 == doc).unwrap_or_else(|| {
                docs.push((doc, Default::default()));
                docs.len() - 1
            });
            docs[at].1[kind as usize].push(n);
        }
    }
    for (doc, changed) in docs {
        host.in_view_of(doc, |h| if !crate::hover_fast::try_fast_state_update(h, &changed) { h.dirty.style = true; });
    }
}

/// `:hover` or `:active` leaves the elements of `previous` for those of `now`. The elements that
/// changed.
pub(crate) fn move_state(host: &mut WebHost, kind: TrackedPseudo, previous: &[NodeId], now: &[NodeId]) -> Vec<NodeId> {
    let bit = if kind == TrackedPseudo::Hover { PseudoState::HOVER } else { PseudoState::ACTIVE };
    let mut changed: Vec<NodeId> = previous.iter().copied().filter(|n| !now.contains(n)).collect();
    for &n in &changed { host.page.dom.set_pseudo_state_direct(n, bit, false); }
    for &n in now.iter().filter(|n| !previous.contains(n)) {
        host.page.dom.set_pseudo_state_direct(n, bit, true);
        changed.push(n);
    }
    state_changed(host, &[(kind, &changed)]);
    changed
}

/// `node` and the elements around it, innermost first.
/// Climbs out of shadow trees through their hosts.
fn chain(dom: &Dom, node: NodeId) -> Vec<NodeId> {
    std::iter::successors(Some(node), |&n| dom.parent(n).or_else(|| dom.shadow_host(n)))
        .take(makepad_web_dom::MAX_TREE_DEPTH)
        .filter(|&n| dom.element_data(n).is_some())
        .collect()
}

/// True for the elements a label can name.
pub(crate) fn is_labelable(data: &ElementData) -> bool {
    data.ns == Namespace::Html
        && matches!(data.tag.as_str(), "input" | "button" | "select" | "textarea")
        && !(data.tag == "input" && input_type(data) == "hidden")
}

/// What a click on `node` acts on: the nearest link, control or label.
fn actor(dom: &Dom, node: NodeId) -> Option<NodeId> {
    chain(dom, node).into_iter().find(|&n| {
        dom.element_data(n).is_some_and(|e| is_link(e) || is_labelable(e) || e.is_html("label"))
    })
}

pub(crate) fn labelled_control(dom: &Dom, doc: NodeId, label: NodeId) -> Option<NodeId> {
    let labelable = |&n: &NodeId| dom.element_data(n).is_some_and(|e| is_labelable(e) || e.form_associated);
    match dom.get_attr(label, "for") {
        Some(id) => dom.get_element_by_id(doc, id).filter(labelable),
        None => dom.descendants(label).find(labelable),
    }
}

pub(crate) fn form_owner(dom: &Dom, _doc: NodeId, control: NodeId) -> Option<NodeId> {
    let data = dom.element_data(control)?;
    let root = dom.subtree_root(control);
    if let Some(id) = data.attr("form") {
        return dom.get_element_by_id(root, id).filter(|&f| dom.is_element(f, Namespace::Html, "form"));
    }
    data.form
        .as_ref()
        .and_then(|f| f.owner)
        .filter(|&f| dom.subtree_root(f) == root)
        .or_else(|| dom.ancestors(control).find(|&a| dom.is_element(a, Namespace::Html, "form")))
}

pub(crate) fn is_submit_button(data: &ElementData) -> bool {
    if data.is_html("button") {
        return crate::form_build::button_type(data) == "submit";
    }
    data.is_html("input") && matches!(input_type(data).as_str(), "submit" | "image")
}

/// Whether a control of `form` ran to the end of its document (see `closed_by_eof`).
pub(crate) fn has_control_closed_by_eof(dom: &Dom, form: NodeId) -> bool {
    let doc = dom.subtree_root(form);
    dom.descendants(doc).any(|n| dom.element_data(n).is_some_and(|e| e.closed_by_eof) && form_owner(dom, doc, n) == Some(form))
}

/// Clears what the user changed in the controls of `form`.
pub(crate) fn reset_form_node(h: &mut WebHost, form: NodeId) {
    let (dom, doc) = (&h.page.dom, h.page.dom.subtree_root(form));
    let controls: Vec<NodeId> = dom
        .descendants(doc)
        .filter(|&n| dom.element_data(n).is_some_and(is_labelable) && form_owner(dom, doc, n) == Some(form))
        .collect();
    for node in controls {
        if let Some(state) = h.page.dom.form_state_mut(node) {
            state.value = None;
            state.checked = None;
            h.dirty.style = true;
        }
        h.attrs.chosen_files.remove(&node);
    }
    let custom: Vec<NodeId> = h.custom_elements.associated.keys().copied().filter(|&n| form_owner(&h.page.dom, doc, n) == Some(form)).collect();
    for node in custom { h.custom_elements.enqueue(node, crate::custom_elements_js::ReactionKind::FormReset); }
    if let Some(focus) = h.input.focus {
        h.input.caret = h.input.caret.min(control_value(&h.page.dom, focus).chars().count());
    }
}

pub(crate) fn set_checked(h: &mut WebHost, node: NodeId, checked: Option<bool>) {
    if let Some(form) = h.page.dom.form_state_mut(node) {
        form.checked = checked;
    }
}

/// Checks a radio button and clears the others of its group.
pub(crate) fn pick_radio(h: &mut WebHost, node: NodeId) {
    let (dom, doc) = (&h.page.dom, h.page.doc);
    let root = dom.subtree_root(node);
    let owner = form_owner(dom, doc, node);
    let others: Vec<NodeId> = match dom.get_attr(node, "name").filter(|n| !n.is_empty()) {
        Some(name) => dom
            .descendants(root)
            .filter(|&n| {
                n != node
                    && dom.element_data(n).is_some_and(|e| {
                        e.is_html("input") && input_type(e) == "radio" && e.attr("name") == Some(name)
                    })
                    && form_owner(dom, doc, n) == owner
            })
            .collect(),
        None => Vec::new(),
    };
    for other in others {
        set_checked(h, other, Some(false));
    }
    set_checked(h, node, Some(true));
}

fn button_mask(button: u8) -> u16 {
    match button { 0 => 1, 1 => 4, 2 => 2, b => 1u16.checked_shl(u32::from(b)).unwrap_or(0) }
}

impl PageSession {
    pub(crate) fn handle_input(&mut self, input: WebInputEvent, events: &mut Events) {
        self.dispatch_input(input, events, Some(WheelAct::Scroll));
    }

    /// A wheel the browser left to the page.
    pub(crate) fn handle_wheel(&mut self, act: WheelAct, dispatch: crate::site_wire::WheelDispatch, at: Point, delta: Point,
        measurer: &mut dyn TextMeasurer) -> Vec<RuntimeEvent> {
        let input = WebInputEvent::Wheel { x: at.x, y: at.y, dx: delta.x, dy: delta.y };
        if act == WheelAct::Scroll {
            return dispatch.deliver(self, |s| s.handle_command(PageCommand::Input(input), measurer));
        }
        self.host.clock.refresh_anim();
        let mut events = Vec::new();
        if act == WheelAct::Ask {
            dispatch.deliver(self, |s| s.dispatch_input(input, &mut events, Some(act)));
        } else {
            self.host.input.wheel_remainder = Point::ZERO;
            let held = self.host.input.wheel_transaction.as_ref().filter(|w| w.at == at)
                .and_then(|w| w.hit).filter(|h| self.host.has_box(h.node));
            let hit = held.or_else(|| self.deep_hit_test(at));
            self.host.event_dispatch_depth += 1;
            let document = self.document;
            self.scroll_by_wheel(hit.as_ref(), at, delta, &mut events);
            if self.document == document { self.host.event_dispatch_depth -= 1; }
        }
        self.settle(measurer, &mut events);
        self.devtools_end_turn();
        events
    }

    /// Deliver the same trusted wheel to the same transaction target, without
    /// the default action the compositor has already performed.
    pub(crate) fn observe_wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32, events: &mut Events) {
        self.dispatch_input(WebInputEvent::Wheel { x, y, dx, dy }, events, None);
    }

    fn dispatch_input(&mut self, input: WebInputEvent, events: &mut Events, wheel: Option<WheelAct>) {
        let document = self.document;
        self.host.input.user_activation = matches!(input, WebInputEvent::MouseDown { .. } | WebInputEvent::MouseUp { .. })
            || matches!(&input, WebInputEvent::KeyDown { key, ctrl: false, meta: false, .. } if key != "Escape")
            || matches!(&input, WebInputEvent::KeyUp { key, ctrl: false, meta: false, .. } if matches!(key.as_str(), "Enter" | " "));
        if self.host.input.user_activation {
            let now = self.host.clock.now();
            self.host.input.record_activation(now);
            self.host.sub.edit.st.last_user_activation_ms = now;
            self.host.sub.on_user_gesture();
        }
        self.host.event_dispatch_depth += 1;
        if matches!(input, WebInputEvent::MouseMove { .. } | WebInputEvent::MouseDown { .. } | WebInputEvent::MouseUp { .. } | WebInputEvent::MouseLeave) {
            // The pointer event brings hover up to date itself.
            self.host.input.hover_deferred = false;
        }
        match input {
            ref input if self.resizer_input(input, events) => {}
            WebInputEvent::MouseLeave => {
                self.update_hover(None, events);
                if self.document != document { return; }
                self.host.input.last_pointer = None;
            }
            WebInputEvent::MouseMove {x,y} => {
                let hit = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                if let Some(n) = hit {
                    self.mouse(n,"pointermove",true,true,0,events);
                    if self.document != document { return; }
                    if !self.host.input.suppress_mouse { self.mouse(n,"mousemove",true,false,0,events); }
                }
                if self.document != document { return; }
                self.drag_range(Point::new(x,y),events);
            }
            WebInputEvent::MouseDown {x,y,button,clicks} => {
                self.host.input.buttons |= button_mask(button);
                let node = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                self.host.input.key_doc = self.host.input.pointer_doc;
                self.host.input.key_scrollers = node.map_or_else(Vec::new, |n| self.scrollers_around(n));
                if let Some(n) = node {
                    // Any button activates, from before the down events to before the up events.
                    let active = self.hover_chain(n);
                    self.set_active(active);
                    let allowed = self.mouse(n,"pointerdown",true,true,button,events);
                    if self.document != document { return; }
                    self.host.input.suppress_mouse = !allowed;
                    let allowed = allowed && self.mouse(n,"mousedown",true,true,button,events);
                    if self.document != document { return; }
                    if button == 0 {
                        self.press(Some(n),allowed,events);
                    }
                    if button == 0 && allowed {
                        if self.document != document { return; }
                        self.edit_click(n, x, y, clicks, events);
                        let dom = &self.host.page.dom;
                        if dom.element_data(n).is_some_and(is_range) && !is_disabled(dom,n) {
                            self.host.input.dragging_range = Some((n,control_value(dom,n)));
                            self.drag_range(Point::new(x,y),events);
                        }
                    }
                } else if button == 0 { self.press(None,true,events); }
            }
            WebInputEvent::MouseUp {x,y,button} => {
                self.host.input.buttons &= !button_mask(button);
                let target = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                let captured = self.host.input.active_capture.is_some();
                if self.host.input.buttons == 0 { self.set_active(Vec::new()); }
                if let Some(n) = target {
                    self.mouse(n,"pointerup",true,true,button,events);
                    if self.document != document { return; }
                    if !self.host.input.suppress_mouse { self.mouse(n,"mouseup",true,true,button,events); }
                }
                if self.document != document { return; }
                if self.host.input.buttons == 0 {
                    self.host.input.suppress_mouse = false;
                    self.host.input.capture = None;
                    self.process_capture(events);
                    if self.document != document { return; }
                }
                if button == 0 {
                    self.drag_range(Point::new(x,y),events);
                    if self.document != document { return; }
                    if let Some((n,start)) = self.host.input.dragging_range.take() {
                        if !is_disabled(&self.host.page.dom,n) && control_value(&self.host.page.dom,n) != start {
                            self.fire(Some(n),"change","Event",true,false,Default::default(),events);
                            if self.document != document { return; }
                        }
                    }
                    self.release(target,events);
                }
                if captured && self.document == document && self.host.input.active_capture.is_none() {
                    let found = self.element_at(Point::new(x,y));
                    self.update_hover(found,events);
                }
            }
            WebInputEvent::Wheel {x,y,dx,dy} => {
                self.host.input.wheel_remainder = Point::ZERO;
                let incarnation = self.host.document_incarnation();
                let point = Point::new(x,y);
                let hit = self.deep_hit_test(point);
                let found = hit.as_ref().map(|h| h.node);
                let node = self.wheel_target(found, point, wheel.is_none()).unwrap_or(self.host.page.doc);
                let client = match &hit {
                    Some(h) if h.node == node => h.frame_point,
                    _ => self.node_frame(node).map_or(point, |frame| self.frame_viewport_point(frame, point)),
                };
                // `mousewheel` listeners hear a wheel that nothing on the path takes as `wheel`.
                let heard = ["wheel", "mousewheel"].iter().any(|kind| self.host.events.has_any_listener(&self.host.page.dom, node, kind));
                let allowed = if heard {
                    // A real `WheelEvent` in pixels (`DOM_DELTA_PIXEL`), as orbit and zoom controls test for.
                    let init = EventInit {numbers:&[("deltaX",dx as f64),("deltaY",dy as f64),("deltaZ",0.0),("deltaMode",0.0),
                        ("clientX",client.x as f64),("clientY",client.y as f64)],
                        pseudo:hit.as_ref().filter(|h| h.node == node).and_then(|h| h.pseudo),..Default::default()};
                    self.fire_node(node,"wheel","WheelEvent",true,wheel.is_some(),init,events)
                } else { true };
                // document.open() replaces the page without changing its history entry.
                let scrolls = allowed && self.document == document && self.host.document_incarnation() == incarnation;
                if scrolls && wheel == Some(WheelAct::Ask) {
                    self.host.input.wheel_remainder = Point::new(dx, dy);
                    if let Some(w) = &mut self.host.input.wheel_transaction { w.hit = w.hit.or(hit); }
                } else if scrolls && wheel == Some(WheelAct::Scroll) {
                    let hit = if self.host.dirty.layout_pending() || self.host.dirty.style { self.deep_hit_test(point) } else { hit };
                    self.scroll_by_wheel(hit.as_ref(), point, Point::new(dx, dy), events);
                    if self.document != document { return; }
                }
            }
            WebInputEvent::KeyDown {..} | WebInputEvent::KeyUp {..} | WebInputEvent::TextInput {..} => self.key_input(&input, events),
            WebInputEvent::Resize {width,height,dpi} => {
                let previous = (self.host.viewport,self.host.dpi);
                self.resize(width,height,dpi);
                if previous != (self.host.viewport,self.host.dpi) {
                    self.fire(None,"resize","Event",false,false,Default::default(),events);
                    if self.document == document { self.notify_media(events); }
                }
            }
            other => self.edit_input(other, events),
        }
        if self.document == document {
            self.host.input.user_activation = false;
            self.host.event_dispatch_depth -= 1;
        }
    }

    /// Scrolls the containers around `hit` and brings hover up to date with them.
    fn scroll_by_wheel(&mut self, hit: Option<&DeepHit>, point: Point, delta: Point, events: &mut Events) {
        let document = self.document;
        if !self.wheel(hit, point, delta, events) || self.document != document { return; }
        if self.host.input.scroll_gesture_active {
            self.host.input.hover_deferred = true;
        } else if let Some(p) = self.host.input.last_pointer {
            self.pointer(p, events);
        }
    }

    /// The element a wheel event at `at`, over `found`, goes to: its transaction's while that
    /// is still shown, else `found`, which a new one starts with.
    fn wheel_target(&mut self, found: Option<NodeId>, at: Point, observed: bool) -> Option<NodeId> {
        let now = self.host.clock.now();
        let (target, hit) = self.host.input.wheel_transaction.take()
            .filter(|w| w.at == at && w.last_ms.is_none_or(|last| now - last <= WHEEL_TRANSACTION_MS) && self.host.has_box(w.target))
            .map(|w| (w.target, w.hit)).or(found.map(|found| (found, None)))?;
        self.host.input.wheel_transaction = Some(WheelTransaction { target, at, observed, hit, last_ms: Some(now) });
        Some(target)
    }

    pub(crate) fn set_focus(&mut self, focus: Option<NodeId>, events: &mut Events) {
        let document = self.document;
        self.host.input.focus_nav_start = None;
        // Focus set on an element (or nowhere) leaves no carousel pseudo-element focused.
        if self.host.input.carousel.focused_pseudo.take().is_some() {
            self.host.dirty.style = true;
        }
        if focus == self.host.input.focus { return; }
        let old = clear_focus(&mut self.host);
        if let Some(old) = old {
            let to = || EventInit { related_target: focus, ..Default::default() };
            self.fire_node(old,"blur","FocusEvent",false,false,to(),events);
            if self.document != document { return; }
            self.fire_node(old,"focusout","FocusEvent",true,false,to(),events);
            if self.document != document { return; }
            // Revalidate: a `blur`/`focusout` handler may have refocused or detached the target.
            if self.host.input.focus.is_some() { return; }
        }
        self.host.input.caret = 0;
        if let Some(new) = focus.filter(|&n| self.host.is_in_active_doc(n) && !is_disabled(&self.host.page.dom, n)) {
            give_focus(&mut self.host, new);
            let from = || EventInit { related_target: old, ..Default::default() };
            self.fire_node(new,"focus","FocusEvent",false,false,from(),events);
            if self.document != document { return; }
            self.fire_node(new,"focusin","FocusEvent",true,false,from(),events);
            if self.document != document { return; }
        }
    }

    fn press(&mut self, node: Option<NodeId>, allowed: bool, events: &mut Events) {
        self.host.input.pressed = node;
        self.host.input.pressed_pseudo = self.host.input.pointer_pseudo;
        if self.host.input.carousel.pressed_pseudo.take().is_some() {
            self.host.dirty.style = true;
        }
        let active = node.map_or_else(Vec::new, |n| self.hover_chain(n));
        self.set_active(active);
        // Canceling the down event prevents focus and editing, but the
        // press/release pair still establishes the target of a click.
        if !allowed { return; }
        if let Some(target) = self.host.input.carousel.pointer_pseudo.filter(|t| !matches!(t, carousel::CarouselTarget::Group { .. })) {
            if self.carousel_press(target, events) {
                return;
            }
        }
        let dom = &self.host.page.dom;
        // What a press focuses: an actor, or an element made focusable by `tabindex`, unless
        // that one only surrounds the editing host pressed in.
        let host = node.and_then(|n| crate::editable::editing_host(&self.host, n)).map(|e| e.0);
        let focusable = node.and_then(|n| chain(dom, n).into_iter().find(|&n| dom.element_data(n).is_some_and(|e| {
            Some(n) == host || is_link(e) || is_labelable(e) || e.is_html("label")
                || e.attr("tabindex").is_some_and(|v| v.trim().parse::<i32>().is_ok())
        })));
        let focus = focusable.and_then(|n| {
            let data = dom.element_data(n)?;
            if data.is_html("label") {
                // A label that is focusable itself keeps the focus when it names no control.
                labelled_control(dom, self.host.owner_document(n), n)
                    .or_else(|| data.attr("tabindex").is_some_and(|v| v.trim().parse::<i32>().is_ok()).then_some(n))
            } else {
                Some(n)
            }
        });
        let focus = focus.filter(|&n| !is_disabled(dom, n)).or(host);
        let document = self.document;
        self.set_focus(focus,events);
        if self.document != document { return; }
        if let Some(node) = node { self.press_option(node, events); }
    }

    fn release(&mut self, node: Option<NodeId>, events: &mut Events) {
        let document = self.document;
        self.set_active(Vec::new());
        let (Some(pressed), Some(released)) = (self.host.input.pressed.take(), node) else {
            return;
        };
        // A click is on what holds both the press and the release.
        self.host.input.pointer_pseudo = match (self.host.input.pressed_pseudo.take(), self.host.input.pointer_pseudo) {
            (Some((a, down)), Some((b, up))) if a == b => down.common(up).map(|pseudo| (a, pseudo)),
            _ => None,
        };
        let around = chain(&self.host.page.dom, released);
        let Some(target) = chain(&self.host.page.dom, pressed).into_iter().find(|n| around.contains(n)) else {
            return;
        };
        let pseudo = std::mem::take(&mut self.host.input.carousel.pressed_pseudo);
        if pseudo.is_some() { self.host.dirty.style = true; }
        // A disabled control takes no clicks. A `fieldset` is none, only what it disables.
        let dom = &self.host.page.dom;
        if is_disabled(dom, target) && !dom.is_element(target, Namespace::Html, "fieldset") { return; }
        if !self.mouse(target,"click",true,true,0,events) || self.document != document { return; }
        if let Some(pseudo) = pseudo.filter(|&p| self.host.input.carousel.pointer_pseudo == Some(p)) {
            return self.carousel_activate(pseudo);
        }
        let Some(actor) = actor(&self.host.page.dom, target) else { return };
        if self.host.page.dom.element_data(actor).is_some_and(|e| e.is_html("label")) {
            if let Some(control) = labelled_control(&self.host.page.dom, self.host.owner_document(actor), actor) {
                self.activate(control, events);
            }
        } else {
            // An image button sends where it was pressed.
            let image = self.host.page.dom.element_data(actor).is_some_and(|e| e.is_html("input") && input_type(e) == "image");
            if let Some(at) = self.host.input.last_pointer.filter(|_| image) {
                self.host.ensure_layout_for_js();
                let rect = crate::elem_bindings::client_bounds(&self.host.paint_tree, &self.host.page.dom, actor);
                let xy = ((at.x - rect.x).round().max(0.0) as i32, (at.y - rect.y).round().max(0.0) as i32);
                self.host.attrs.image_submit_coords.insert(actor, xy);
            }
            self.activate(actor, events);
            self.host.attrs.image_submit_coords.remove(&actor);
        }
    }

    /// What a click, or Enter on the focused element, does.
    pub(crate) fn activate(&mut self, node: NodeId, events: &mut Events) {
        let Some(data) = self.host.page.dom.element_data(node) else { return };
        if is_link(data) {
            let target = data.attr("target").map(str::to_owned);
            let download = data.attr("download").map(str::to_owned);
            let noreferrer = data.attr("rel").is_some_and(|r| r.split_ascii_whitespace().any(|t| t.eq_ignore_ascii_case("noreferrer")));
            match self.link_target(node) {
                // Aimed at another frame, it runs there, and a string result replaces that document.
                Some(url) if url.scheme() == "javascript" => match self.host.resolve_target(node, target.as_deref()) {
                    NavTarget::Frame(iframe) if self.node_frame(node) != Some(iframe) => {
                        let source = self.node_frame(node);
                        if crate::frame_proxy::contexts_same_origin_domain(&self.host, source, Some(iframe)) && self.ensure_frame_for_navigation(iframe) {
                            let load_id = self.host.frames.by_iframe[&iframe].load_id;
                            self.navigate_frame_javascript(iframe, load_id, self.host.owner_document(node), url, events);
                        }
                    }
                    _ => self.run_javascript_url(node, &url, events),
                },
                // A same-origin (or `data:` / `blob:`) `<a download>` saves what it names.
                Some(url) if download.is_some() && (matches!(url.scheme(), "data" | "blob")
                    || url.origin().same_origin(&self.document_url_of(node).origin())) => {
                    let name = download.unwrap_or_default();
                    self.host.input.download_hint = Some((url.to_string(), name));
                    self.navigate(url, false, events);
                }
                Some(url) => {
                    let to = self.host.resolve_target(node, target.as_deref());
                    if to != NavTarget::NewTab || !self.open_link_window(node, target.as_deref(), &url, events) {
                        self.follow(to, url, noreferrer, events);
                    }
                }
                None => {}
            }
            return;
        }
        if is_disabled(&self.host.page.dom, node) {
            return;
        }
        if is_submit_button(data) {
            return self.submit(node, Some(node), events);
        }
        let kind = if data.is_html("input") { input_type(data) } else { String::new() };
        let reset = kind == "reset"
            || (data.is_html("button") && data.attr("type").is_some_and(|t| t.eq_ignore_ascii_case("reset")));
        if reset {
            if let Some(form) = form_owner(&self.host.page.dom, self.host.page.dom.subtree_root(node), node) {
                if self.js.is_none() { return reset_form_node(&mut self.host, form); }
                self.in_realm_of(form, events, |cx| crate::platform_js::reset_with_event(cx, form));
            }
        } else if kind == "checkbox" {
            let on = !is_checked(data);
            set_checked(&mut self.host, node, Some(on));
            self.control_changed(node,events);
        } else if kind == "radio" {
            pick_radio(&mut self.host, node);
            self.control_changed(node,events);
        } else if data.is_html("select") && !is_list_box(data) {
            self.step_select(node, 1, true);
            self.control_changed(node,events);
        }
    }

    pub(crate) fn control_changed(&mut self,node: NodeId,events: &mut Events) {
        let document = self.document;
        self.fire_node(node,"input","Event",true,false,Default::default(),events);
        if self.document != document { return; }
        self.fire_node(node,"change","Event",true,false,Default::default(),events);
    }


    /// Sends the form `control` belongs to.
    fn submit(&mut self, control: NodeId, submitter: Option<NodeId>, events: &mut Events) {
        let Some(form) = form_owner(&self.host.page.dom, self.host.page.dom.subtree_root(control), control) else { return };
        let user_activated = self.host.has_user_activation();
        if has_control_closed_by_eof(&self.host.page.dom, form) {
            self.fire_node(form, "error", "Event", false, false, Default::default(), events);
            return;
        }
        let Some(entries) = self.begin_submission(form, submitter, events) else { return };
        if user_activated { self.host.input.consume_transient_activation(); }
        self.send_form(PendingFormSubmit { form, submitter, entries, user_activated }, events);
    }

    /// Submits `form` as the user asked, as far as script sees it: the entries to send, or `None`
    /// when a listener stopped it.
    fn begin_submission(&mut self, form: NodeId, submitter: Option<NodeId>, events: &mut Events) -> Option<EntryList> {
        if self.js.is_none() {
            let charset = submission_charset(&self.host, form);
            return Some(form_entries(&mut self.host, form, submitter, charset));
        }
        let document = self.document;
        self.in_realm_of(form, events, |cx| form_entries::begin_submission(cx, form, submitter, true))
            .flatten().filter(|_| self.document == document)
    }

    /// Runs `steps` as a turn of its own in the window of `node`; `None` when they throw.
    fn in_realm_of<T>(&mut self, node: NodeId, events: &mut Events, steps: impl FnOnce(&mut JsContext) -> JsResult<T>) -> Option<T> {
        self.set_fuel(self.config.turn_ops_budget);
        let document = self.document;
        let previous = self.switch_realm(self.node_frame(node));
        let result = self.js.as_mut()?.with_context(Some(&mut self.host), steps);
        self.record_ops();
        if self.document == document { self.switch_realm(previous); }
        let value = result.map_err(|e| self.report_error(e)).ok();
        self.microtasks(events);
        self.after_turn(events);
        value
    }

    /// Sends a form whose entries are made: the submitter's `formaction` / `formmethod` /
    /// `formenctype` over the form's own, then a GET with the entries as the query or a POST
    /// with them as the body.
    fn send_form(&mut self, submission: PendingFormSubmit, events: &mut Events) {
        let PendingFormSubmit { form, submitter, entries, user_activated } = submission;
        let doc = self.host.owner_document(form);
        let (base, own_url) = (self.host.document_base(doc), self.document_url_of(form));
        let dom = &self.host.page.dom;
        let submitter = submitter.filter(|&s| dom.element_data(s).is_some_and(is_submit_button));
        let attr = |own: &str, of_form: &str| {
            submitter.and_then(|s| dom.get_attr(s, own)).or_else(|| dom.get_attr(form, of_form)).map(|v| v.trim().to_ascii_lowercase())
        };
        let post = match attr("formmethod", "method").as_deref() {
            Some("dialog") => return,
            Some("post") => true,
            _ => false,
        };
        let enctype = attr("formenctype", "enctype").unwrap_or_default();
        let target = submitter.and_then(|s| dom.get_attr(s, "formtarget")).or_else(|| dom.get_attr(form, "target")).map(str::to_owned);
        let action = submitter.and_then(|s| dom.get_attr(s, "formaction")).or_else(|| dom.get_attr(form, "action"));
        let action = match action.map(str::trim).filter(|a| !a.is_empty()) {
            Some(action) => Url::parse_with_base(action, &base),
            None => Ok(own_url),
        };
        let action = match action {
            Ok(url) if url.scheme() == "javascript" => {
                self.host.settle_meta_policies(doc);
                if !self.host.csp_allows_url(doc, "form-action", &url) { return self.report_violations(events); }
                return self.run_javascript_url(form, &url, events);
            }
            Ok(url) => url,
            Err(err) => return console(events, format!("the form's address is not usable: {err}")),
        };
        let charset = submission_charset(&self.host, form);
        let mut job = if post {
            let (body, content_type) = form_entries::form_body(&entries, &enctype, charset, self.config.random_bytes);
            NavFetchJob { method: "POST".into(), headers: vec![("Content-Type".into(), content_type.into())], body,
                ..self.host.doc_nav(doc, action) }
        } else {
            // HTML "mutate action URL" replaces the query, even on an opaque
            // path such as a data: action, and leaves its fragment intact.
            let mut url = action;
            url.set_search(&format!("?{}", form_entries::urlencoded(&entries, charset)));
            self.host.doc_nav(doc, url)
        };
        job.user_activated = user_activated;
        self.host.settle_meta_policies(doc);
        self.host.upgrade_insecure(doc, &mut job.url);
        if !self.host.csp_allows_url(doc, "form-action", &job.url) { return self.report_violations(events); }
        match self.host.resolve_target(form, target.as_deref()) {
            NavTarget::Top => self.navigate_with(job, events),
            NavTarget::Frame(iframe) => {
                self.host.record_frame_navigation(iframe, &job.url, doc);
                crate::frames_nav::navigate_iframe_job(self, iframe, job, events)
            },
            NavTarget::NewTab if !self.host.frames.hosted_popups => self.submit_to_window(form, target.as_deref(), job, events),
            NavTarget::NewTab if post => console(events, format!("a form POST into a new hosted window is not supported yet: {}", job.url)),
            NavTarget::NewTab => if !self.open_link_window(form, target.as_deref(), &job.url, events) {
                self.open_in_new_tab(job.url, false, events)
            },
        }
    }

    /// Carries out what script asked of the page in its turn: a form
    /// submission, then a `<meta http-equiv="refresh">` once nothing loads.
    pub(crate) fn run_page_requests(&mut self, events: &mut Events) {
        crate::frames_nav::resume_waiting_frames(self, events);
        self.unload_removed_frames(events);
        let mut submitted = false;
        for link in std::mem::take(&mut self.host.page.pending_link_clicks) {
            if self.host.is_in_active_doc(link) {
                self.activate(link, events);
            }
        }
        for req in std::mem::take(&mut self.host.page.pending_form_submits) {
            if self.host.is_in_active_doc(req.form) {
                self.send_form(req, events);
                submitted = true;
            }
        }
        if submitted { return; }
        if self.pending.is_some() { return; }
        let Some(url) = self.host.page.pending_refresh.take() else { return };
        let hops = self.refresh_hops;
        if hops >= 8 {
            return console(events, format!("too many refreshes in a row, stopped before {url}"));
        }
        let restore = url.fragment().map(|f| crate::session::Restore::Fragment(f.to_string()));
        let job = NavFetchJob { user_activated: false, ..self.host.page_nav(url) };
        self.fetch_document_with(job, Intent::ReplaceDocument, restore, events);
        self.refresh_hops = hops + 1;
    }


}

/// Whether following `link` does more than move the top window: it sits in a frame, names a
/// target (its own or `<base target>`), or downloads.
pub(crate) fn link_leaves_place(h: &WebHost, link: NodeId) -> bool {
    let dom = &h.page.dom;
    let doc = h.owner_document(link);
    doc != h.page.doc || dom.get_attr(link, "download").is_some()
        || dom.get_attr(link, "target").or_else(|| dom.descendants(doc)
            .find_map(|n| dom.element_data(n).filter(|e| e.is_html("base")).and_then(|e| e.attr("target"))))
            .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("_self"))
}
