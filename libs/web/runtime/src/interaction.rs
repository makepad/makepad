#![forbid(unsafe_code)]
//! What the pointer and the keyboard do to a page: hover and cursor, links,
//! labels, form controls, form submission and scrolling.
//!
//! Cost: a pointer or wheel event is one hit test (one walk of the laid-out
//! tree). It restyles only when the page has rules for the state that changed,
//! and a scroll marks nothing but the paint dirty.

use crate::dom_adapter::{is_checked, is_disabled, is_link};
use crate::fetch_worker::NavFetchJob;
use crate::js_host::{field, with_host, WebHost};
use crate::session::{console, page_event, Events, Intent, PageSession};
use crate::tree_build::{control_value, form_body, is_range, range_params, layout_id, dom_node, input_type, is_text_control, options, selected_option};
use crate::RuntimeEvent;
use crate::form_build::{replace_selection, select_text, text_selection};
use crate::editable::byte_at16;
use crate::events_js::{EventInit, LiveEvent};
use makepad_js::JsValue;
use makepad_web_css::Overflow;
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId, PseudoState};
use makepad_web_net::{Url, UrlSearchParams};
use makepad_web_types::{CursorKind, PageEvent, Point, WebInputEvent};
use crate::frame_input::{NavTarget, WheelScrollResult};
use crate::scroll::ScrollPort;
use crate::tree_build::carousel;
#[path = "interaction_hit.rs"]
mod interaction_hit;
#[path = "interaction_keys.rs"]
mod keys;
#[path = "carousel_active.rs"]
pub(crate) mod carousel_active;

/// What an arrow key scrolls, in CSS px.
const LINE_STEP: f32 = 40.0;
/// What a page key scrolls, as part of the viewport's height.
const PAGE_STEP: f32 = 0.875;

const TRANSIENT_ACTIVATION_MS: f64 = 5000.0;

#[derive(Default)]
pub(crate) struct InputState {
    pub focus: Option<NodeId>,
    /// Elements whose `PseudoState::FOCUS_WITHIN` bit is currently set (for O(1) `:focus-within`).
    pub focus_within: Vec<NodeId>,
    /// Sequential navigation position after following a marker (node, include this node).
    pub focus_nav_start: Option<(NodeId, bool)>,
    /// True during a user input that can activate a navigation.
    pub user_activation: bool,
    pub transient_activation_at_ms: Option<f64>,
    /// The caret in the focused text field, in `char`s.
    pub caret: usize,
    /// The elements under the pointer, innermost first.
    hover: Vec<NodeId>,
    active: Vec<NodeId>,
    pressed: Option<NodeId>,
    last_pointer: Option<Point>,
    movement: Point,
    pub buttons: u16,
    pub capture: Option<NodeId>,
    dragging_range: Option<(NodeId,String)>,
    cursor: CursorKind,
    pub hovered_url: Option<String>,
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
    key_doc: Option<NodeId>,
    /// True while the host reports a continuous scroll gesture (a trackpad pan, its
    /// momentum): wheel ticks then latch `hover_deferred` instead of updating `:hover`
    /// and the hovered link, which the gesture's end or the next pointer event does once.
    pub(crate) scroll_gesture_active: bool,
    pub(crate) hover_deferred: bool,
    /// The ports the gesture scrolled, whose `scrollend` fires once when it ends.
    pub(crate) gesture_scrolled_ports: Vec<ScrollPort>,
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
    }

    pub fn has_transient_activation(&self, now_ms: f64) -> bool {
        self.transient_activation_at_ms.is_some_and(|at| now_ms >= at && now_ms - at <= TRANSIENT_ACTIVATION_MS)
    }

    pub fn consume_transient_activation(&mut self) {
        self.transient_activation_at_ms = None;
    }

    pub fn forget(&mut self, freed: &std::collections::HashSet<NodeId>) {
        self.hover.retain(|n| !freed.contains(n));
        self.active.retain(|n| !freed.contains(n));
        self.focus = self.focus.filter(|n| !freed.contains(n));
        self.focus_nav_start = self.focus_nav_start.filter(|(n, _)| !freed.contains(n));
        self.pressed = self.pressed.filter(|n| !freed.contains(n));
        self.capture = self.capture.filter(|n| !freed.contains(n));
        self.dragging_range = self.dragging_range.take().filter(|(n,_)| !freed.contains(n));
        self.pointer_frame = self.pointer_frame.filter(|(n, _)| !freed.contains(n));
        self.pointer_doc = self.pointer_doc.filter(|n| !freed.contains(n));
        self.key_doc = self.key_doc.filter(|n| !freed.contains(n));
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
    let named = match dom.get_attr(label, "for") {
        Some(id) => dom.get_element_by_id(doc, id),
        None => dom.descendants(label).find(|&n| dom.element_data(n).is_some_and(is_labelable)),
    };
    named.filter(|&n| dom.element_data(n).is_some_and(is_labelable))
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

/// The fields `form` sends, in document order.
pub(crate) fn form_fields(dom: &Dom, doc: NodeId, form: NodeId, submitter: Option<NodeId>) -> UrlSearchParams {
    form_fields_with_coords(dom, doc, form, submitter, None)
}

pub(crate) fn form_fields_with_coords(
    dom: &Dom,
    _doc: NodeId,
    form: NodeId,
    submitter: Option<NodeId>,
    image_coords: Option<(i32, i32)>,
) -> UrlSearchParams {
    let mut params = UrlSearchParams::default();
    let doc = dom.subtree_root(form);
    for node in dom.descendants(doc) {
        let Some(data) = dom.element_data(node) else { continue };
        if !is_labelable(data) && !(data.is_html("input") && input_type(data) == "hidden") {
            continue;
        }
        if is_disabled(dom, node) || form_owner(dom, doc, node) != Some(form) {
            continue;
        }
        if submitter == Some(node) && data.is_html("input") && input_type(data) == "image" {
            let (ix, iy) = image_coords.unwrap_or((0, 0));
            let name = data.attr("name").unwrap_or("");
            let prefix = if name.is_empty() { String::new() } else { format!("{name}.") };
            params.append(&format!("{prefix}x"), &ix.to_string());
            params.append(&format!("{prefix}y"), &iy.to_string());
            continue;
        }
        let Some(name) = data.attr("name").filter(|n| !n.is_empty()) else { continue };
        match data.tag.as_str() {
            "select" => {
                let options = options(dom, node);
                if let Some(i) = selected_option(dom, node, &options) {
                    if !is_disabled(dom, options[i].node) {
                        params.append(name, &options[i].value);
                    }
                }
            }
            "textarea" => {
                let value = control_value(dom, node).replace("\r\n", "\n").replace('\n', "\r\n");
                params.append(name, &value);
            }
            "button" => {
                if submitter == Some(node) {
                    params.append(name, &control_value(dom, node));
                }
            }
            _ => match input_type(data).as_str() {
                "checkbox" | "radio" => {
                    if is_checked(data) {
                        params.append(name, data.attr("value").unwrap_or("on"));
                    }
                }
                "submit" => {
                    if submitter == Some(node) {
                        params.append(name, &control_value(dom, node));
                    }
                }
                "button" | "reset" | "image" | "file" => {}
                _ => params.append(name, &control_value(dom, node)),
            },
        }
    }
    params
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
    }
    if let Some(focus) = h.input.focus {
        h.input.caret = h.input.caret.min(control_value(&h.page.dom, focus).chars().count());
    }
}

pub(crate) fn set_checked(h: &mut WebHost, node: NodeId, checked: Option<bool>) {
    if let Some(form) = h.page.dom.form_state_mut(node) {
        form.checked = checked;
        h.dirty.style = true;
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
            WebInputEvent::MouseLeave => {
                self.update_hover(None, events);
                if self.document != document { return; }
                self.host.input.last_pointer = None;
            }
            WebInputEvent::MouseMove {x,y} => {
                let hit = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                if let Some(n) = self.capture_target().or(hit) {
                    self.mouse(n,"pointermove",true,true,0,events);
                    if self.document != document { return; }
                    self.mouse(n,"mousemove",true,false,0,events);
                }
                if self.document != document { return; }
                self.drag_range(Point::new(x,y),events);
            }
            WebInputEvent::MouseDown {x,y,button,clicks} => {
                self.host.input.buttons |= button_mask(button);
                let node = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                self.host.input.key_doc = self.host.input.pointer_doc;
                if let Some(n) = self.capture_target().or(node) {
                    let allowed = self.mouse(n,"pointerdown",true,true,button,events);
                    if self.document != document { return; }
                    let allowed = allowed && self.mouse(n,"mousedown",true,true,button,events);
                    if self.document != document { return; }
                    if button == 0 && allowed {
                        self.press(Some(n),events);
                        if self.document != document { return; }
                        self.edit_click(n, x, y, clicks, events);
                        let dom = &self.host.page.dom;
                        if dom.element_data(n).is_some_and(is_range) && !is_disabled(dom,n) {
                            self.host.input.dragging_range = Some((n,control_value(dom,n)));
                            self.drag_range(Point::new(x,y),events);
                        }
                    }
                } else if button == 0 { self.press(None,events); }
            }
            WebInputEvent::MouseUp {x,y,button} => {
                self.host.input.buttons &= !button_mask(button);
                let node = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                let target = self.capture_target().or(node);
                if let Some(n) = target {
                    self.mouse(n,"pointerup",true,true,button,events);
                    if self.document != document { return; }
                    self.mouse(n,"mouseup",true,true,button,events);
                }
                if self.document != document { return; }
                if self.host.input.buttons == 0 { self.host.input.capture = None; }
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
            }
            WebInputEvent::Wheel {x,y,dx,dy} => {
                let point = Point::new(x,y);
                let hit = self.deep_hit_test(point);
                let node = hit.as_ref().map_or(self.host.page.doc, |h| h.node);
                let client = hit.as_ref().map_or(point, |h| h.frame_point);
                let allowed = if self.host.events.has_any_listener(&self.host.page.dom, node, "wheel") {
                    // A real `WheelEvent` in pixels (`DOM_DELTA_PIXEL`), as orbit and zoom controls test for.
                    let init = EventInit {numbers:&[("deltaX",dx as f64),("deltaY",dy as f64),("deltaZ",0.0),("deltaMode",0.0),
                        ("clientX",client.x as f64),("clientY",client.y as f64)],..Default::default()};
                    self.fire_node(node,"wheel","WheelEvent",true,true,init,events)
                } else { true };
                if allowed && self.document == document {
                    let hit = if self.host.dirty.layout_pending() || self.host.dirty.style { self.deep_hit_test(point) } else { hit };
                    let scrolled = match &hit {
                        Some(h) if h.frame.is_some() => self.wheel_in_frame(h, dx, dy),
                        _ => self.wheel(hit.as_ref().map(|h| h.layout_id), dx, dy).map_or(WheelScrollResult::None, WheelScrollResult::Top),
                    };
                    // One `scroll` on the port that moved (none when nothing did), then hover.
                    match scrolled {
                        WheelScrollResult::Top(port) => self.user_scrolled(port, events),
                        WheelScrollResult::Frame { iframe, port } => self.frame_scrolled(iframe, port, events),
                        WheelScrollResult::None => {}
                    }
                    if self.document != document { return; }
                    if scrolled != WheelScrollResult::None {
                        if self.host.input.scroll_gesture_active {
                            self.host.input.hover_deferred = true;
                        } else if let Some(p) = self.host.input.last_pointer {
                            self.pointer(p,events);
                            if self.document != document { return; }
                        }
                    }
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

    pub(crate) fn set_focus(&mut self, focus: Option<NodeId>, events: &mut Events) {
        let document = self.document;
        self.host.input.focus_nav_start = None;
        // Focus set on an element (or nowhere) leaves no carousel pseudo-element focused.
        if self.host.input.carousel.focused_pseudo.take().is_some() {
            self.host.dirty.style = true;
        }
        if focus == self.host.input.focus { return; }
        let old = self.host.input.focus;
        if let Some(old) = old {
            let old_within = crate::hover_fast::clear_focus_pseudo(&mut self.host, old);
            self.host.input.focus = None;
            if !crate::hover_fast::try_fast_focus_update(&mut self.host, &[old], &old_within) {
                self.host.dirty.style = true;
            }
            self.update_control_focus_visual(old);
            self.fire_node(old,"blur","Event",false,false,Default::default(),events);
            if self.document != document { return; }
            self.fire_node(old,"focusout","Event",true,false,Default::default(),events);
            if self.document != document { return; }
            // Revalidate: a `blur`/`focusout` handler may have refocused or detached the target.
            if self.host.input.focus.is_some() { return; }
        }
        self.host.input.caret = 0;
        let focus = focus.filter(|&n| self.host.is_in_active_doc(n) && !is_disabled(&self.host.page.dom, n));
        self.host.input.focus = focus;
        if let Some(new) = focus {
            let new_within = crate::hover_fast::set_focus_pseudo(&mut self.host, new);
            if self.host.page.dom.element_data(new).is_some_and(is_text_control) {
                crate::form_build::focus_text(&mut self.host, new);
            }
            if !crate::hover_fast::try_fast_focus_update(&mut self.host, &[new], &new_within) {
                self.host.dirty.style = true;
            }
            self.update_control_focus_visual(new);
            self.fire_node(new,"focus","Event",false,false,Default::default(),events);
            if self.document != document { return; }
            self.fire_node(new,"focusin","Event",true,false,Default::default(),events);
            if self.document != document { return; }
        }
    }

    fn update_control_focus_visual(&mut self, n: NodeId) {
        if self.host.dirty.style { return; }
        crate::editable::invalidate_focus_text_overflow(&mut self.host, n);
        if self.patch_form(n) {
            self.host.dirty.paint = true;
        } else if self.host.page.dom.element_data(n).is_some_and(|e| is_text_control(e) || is_range(e)) {
            if self.host.page.dom.element_data(n).is_some_and(|e| e.is_html("textarea")) {
                if !self.host.dirty.local_layout_roots.contains(&n) {
                    self.host.dirty.local_layout_roots.push(n);
                }
            } else {
                self.host.dirty.layout = true;
            }
        }
    }

    fn press(&mut self, node: Option<NodeId>, events: &mut Events) {
        self.host.input.pressed = node;
        if self.host.input.carousel.pressed_pseudo.take().is_some() {
            self.host.dirty.style = true;
        }
        if let Some(target) = self.host.input.carousel.pointer_pseudo.filter(|t| !matches!(t, carousel::CarouselTarget::Group { .. })) {
            let active = node.map_or_else(Vec::new, |n| self.hover_chain(n));
            self.set_active(active);
            if self.carousel_press(target, events) {
                return;
            }
        }
        let active = node.map_or_else(Vec::new, |n| self.hover_chain(n));
        self.set_active(active);
        let dom = &self.host.page.dom;
        let focus = node.and_then(|n| actor(dom, n)).and_then(|n| {
            if dom.element_data(n)?.is_html("label") {
                labelled_control(dom, self.host.owner_document(n), n)
            } else {
                Some(n)
            }
        });
        let focus = focus.filter(|&n| !is_disabled(dom, n)).or_else(|| node.and_then(|n| crate::editable::editing_host(&self.host, n)).map(|e| e.0));
        self.set_focus(focus,events);
    }

    fn release(&mut self, node: Option<NodeId>, events: &mut Events) {
        let document = self.document;
        self.set_active(Vec::new());
        let (Some(pressed), Some(released)) = (self.host.input.pressed.take(), node) else {
            return;
        };
        // A click is on what holds both the press and the release.
        let around = chain(&self.host.page.dom, released);
        let Some(target) = chain(&self.host.page.dom, pressed).into_iter().find(|n| around.contains(n)) else {
            return;
        };
        let pseudo = std::mem::take(&mut self.host.input.carousel.pressed_pseudo);
        if pseudo.is_some() { self.host.dirty.style = true; }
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
            self.activate(actor, events);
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
                Some(url) if url.scheme() == "javascript" => self.run_javascript_url(node, &url, events),
                // A same-origin (or `data:` / `blob:`) `<a download>` saves what it names.
                Some(url) if download.is_some() && (matches!(url.scheme(), "data" | "blob")
                    || url.origin().same_origin(&self.document_url_of(node).origin())) => {
                    let name = download.unwrap_or_default();
                    self.host.input.download_hint = Some((url.to_string(), name));
                    self.navigate(url, false, events);
                }
                Some(url) => {
                    let to = self.resolve_target(node, target.as_deref());
                    self.follow(to, url, noreferrer, events);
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
                if self.fire_node(form,"reset","Event",true,true,Default::default(),events) {
                    reset_form_node(&mut self.host, form);
                }
            }
        } else if kind == "checkbox" {
            let on = !is_checked(data);
            set_checked(&mut self.host, node, Some(on));
            self.control_changed(node,events);
        } else if kind == "radio" {
            pick_radio(&mut self.host, node);
            self.control_changed(node,events);
        } else if data.is_html("select") {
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
        self.execute_form_submit(form, submitter, true, user_activated, events);
    }

    /// Fires a cancelable `submit` at `form` whose `submitter` is the button.
    fn fire_submit(&mut self, form: NodeId, submitter: Option<NodeId>, events: &mut Events) -> bool {
        self.set_fuel(self.config.turn_ops_budget);
        if self.js.is_none() { return true; }
        let document = self.document;
        let previous = self.switch_realm(self.node_frame(form));
        let Some(js) = &mut self.js else { return true };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let (target, event) = with_host(cx, |vm, h| fire_submit_event(vm, h, form, submitter))?;
            crate::events_js::dispatch(cx, target, event)
        });
        self.record_ops();
        if self.document == document { self.switch_realm(previous); }
        let allowed = result.unwrap_or_else(|e| { self.report_error(e); false });
        self.microtasks(events);
        self.after_turn(events);
        allowed
    }

    /// The HTML form submission algorithm: the `submit` event when
    /// `fire_event`, the submitter's `formaction` / `formmethod` /
    /// `formenctype` over the form's own, then a GET with the fields as the
    /// query or a POST with them as the body.
    pub(crate) fn execute_form_submit(&mut self, form: NodeId, submitter: Option<NodeId>, fire_event: bool,
        user_activated: bool, events: &mut Events) {
        let document = self.document;
        if fire_event && (!self.fire_submit(form, submitter, events) || self.document != document) { return; }
        if fire_event && user_activated {
            self.host.input.consume_transient_activation();
        }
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
            Ok(url) if url.scheme() == "javascript" => return self.run_javascript_url(form, &url, events),
            Ok(url) => url,
            Err(err) => return console(events, format!("the form's address is not usable: {err}")),
        };
        let params = form_fields(dom, doc, form, submitter);
        let mut job = if post {
            let (body, content_type) = form_body(&params.0, &enctype, self.config.random_bytes);
            NavFetchJob { method: "POST".into(), headers: vec![("Content-Type".into(), content_type)], body,
                ..self.host.doc_nav(doc, action) }
        } else {
            let target = Url::parse(crate::session::document_part(&action.to_string()))
                .and_then(|bare| Url::parse_with_base(&format!("?{params}"), &bare));
            match target {
                Ok(url) => self.host.doc_nav(doc, url),
                Err(err) => return console(events, format!("the form's address is not usable: {err}")),
            }
        };
        job.user_activated = user_activated;
        match self.resolve_target(form, target.as_deref()) {
            NavTarget::Top => self.navigate_with(job, events),
            NavTarget::Frame(iframe) => crate::frames_nav::navigate_iframe_job(self, iframe, job, events),
            NavTarget::NewTab if post => console(events, format!("a form POST into another browsing context is not supported yet: {}", job.url)),
            NavTarget::NewTab => self.open_in_new_tab(job.url, false, events),
        }
    }

    /// Carries out what script asked of the page in its turn: a form
    /// submission, then a `<meta http-equiv="refresh">` once nothing loads.
    pub(crate) fn run_page_requests(&mut self, events: &mut Events) {
        if let Some(req) = self.host.page.pending_form_submit.take() {
            if self.host.is_in_active_doc(req.form) {
                return self.execute_form_submit(req.form, req.submitter, false, req.user_activated, events);
            }
        }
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

/// A `submit` event at `form`, its `submitter` the button or `null`.
pub(crate) fn fire_submit_event(vm: &mut makepad_js::vm::Vm, h: &mut WebHost, form: NodeId, submitter: Option<NodeId>)
    -> makepad_js::error::JsResult<(JsValue, JsValue)> {
    let target = h.wrap_node(vm, form);
    let submitter = submitter.map_or(JsValue::NULL, |s| h.wrap_node(vm, s));
    let (_, event) = h.new_event(vm, "Event", LiveEvent::new("submit", true, true, JsValue::NULL));
    field(vm, event.as_obj().unwrap(), "submitter", submitter);
    Ok((target, event))
}
