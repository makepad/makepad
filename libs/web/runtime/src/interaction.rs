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
use crate::tree_build::{control_value, is_range, range_params, layout_id, dom_node, input_type, is_text_control, options, selected_option};
use crate::RuntimeEvent;
use crate::events_js::{EventInit, LiveEvent};
use makepad_js::JsValue;
use makepad_web_css::Overflow;
use makepad_web_dom::{Dom, ElementData, Namespace, NodeId, PseudoState};
use makepad_web_net::{Url, UrlSearchParams};
use makepad_web_paint::hit_test;
use makepad_web_types::{CursorKind, PageEvent, Point, WebInputEvent};

/// What an arrow key scrolls, in CSS px.
const LINE_STEP: f32 = 40.0;
/// What a page key scrolls, as part of the viewport's height.
const PAGE_STEP: f32 = 0.875;

#[derive(Default)]
pub(crate) struct InputState {
    pub focus: Option<NodeId>,
    /// True during a user input that can activate a navigation.
    pub user_activation: bool,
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
}

impl InputState {
    pub fn forget(&mut self, freed: &std::collections::HashSet<NodeId>) {
        self.hover.retain(|n| !freed.contains(n));
        self.active.retain(|n| !freed.contains(n));
        self.focus = self.focus.filter(|n| !freed.contains(n));
        self.pressed = self.pressed.filter(|n| !freed.contains(n));
        self.capture = self.capture.filter(|n| !freed.contains(n));
        self.dragging_range = self.dragging_range.take().filter(|(n,_)| !freed.contains(n));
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
fn is_labelable(data: &ElementData) -> bool {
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

pub(crate) fn form_owner(dom: &Dom, doc: NodeId, control: NodeId) -> Option<NodeId> {
    let data = dom.element_data(control)?;
    if let Some(id) = data.attr("form") {
        return dom.get_element_by_id(doc, id).filter(|&f| dom.is_element(f, Namespace::Html, "form"));
    }
    data.form
        .as_ref()
        .and_then(|f| f.owner)
        .or_else(|| dom.ancestors(control).find(|&a| dom.is_element(a, Namespace::Html, "form")))
}

pub(crate) fn is_submit_button(data: &ElementData) -> bool {
    if data.is_html("button") {
        let kind = data.attr("type").map(|t| t.trim().to_ascii_lowercase());
        return !matches!(kind.as_deref(), Some("button" | "reset"));
    }
    data.is_html("input") && matches!(input_type(data).as_str(), "submit" | "image")
}

/// The fields `form` sends, in document order.
pub(crate) fn form_fields(dom: &Dom, doc: NodeId, form: NodeId, submitter: Option<NodeId>) -> UrlSearchParams {
    let mut params = UrlSearchParams::default();
    for node in dom.descendants(doc) {
        let Some(data) = dom.element_data(node) else { continue };
        if !is_labelable(data) && !(data.is_html("input") && input_type(data) == "hidden") {
            continue;
        }
        if is_disabled(dom, node) || form_owner(dom, doc, node) != Some(form) {
            continue;
        }
        if submitter == Some(node) && data.is_html("input") && input_type(data) == "image" {
            // The activation point is not known: (0, 0), named after the button.
            let name = data.attr("name").unwrap_or("");
            let prefix = if name.is_empty() { String::new() } else { format!("{name}.") };
            params.append(&format!("{prefix}x"), "0");
            params.append(&format!("{prefix}y"), "0");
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
                    params.append(name, data.attr("value").unwrap_or(""));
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

/// Byte offset of `char` number `at`.
fn byte_at(text: &str, at: usize) -> usize {
    text.char_indices().nth(at).map_or(text.len(), |(i, _)| i)
}

/// The legacy `keyCode` / `which` of a key, as pages still test (`e.keyCode === 13`).
fn legacy_key_code(key: &str) -> f64 {
    let code = match key {
        "Enter" => 13, "Escape" => 27, "Backspace" => 8, "Tab" => 9, " " => 32, "ArrowLeft" => 37, "ArrowUp" => 38,
        "ArrowRight" => 39, "ArrowDown" => 40, "Delete" => 46, "Shift" => 16, "Control" => 17, "Alt" => 18,
        "Meta" => 91, "PageUp" => 33, "PageDown" => 34, "End" => 35, "Home" => 36,
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
        _ => 0,
    };
    f64::from(code)
}

/// Clears what the user changed in the controls of `form`.
pub(crate) fn reset_form_node(h: &mut WebHost, form: NodeId) {
    let (dom, doc) = (&h.page.dom, h.page.doc);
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
    let owner = form_owner(dom, doc, node);
    let others: Vec<NodeId> = match dom.get_attr(node, "name").filter(|n| !n.is_empty()) {
        Some(name) => dom
            .descendants(doc)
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

/// The body and `Content-Type` of a POST of `fields` as `enctype`.
fn form_body(fields: &[(String, String)], enctype: &str, random_bytes: fn(&mut [u8]) -> std::io::Result<()>) -> (Vec<u8>, String) {
    match enctype {
        "multipart/form-data" => {
            let mut entropy = [0u8; 16];
            let _ = random_bytes(&mut entropy);
            let boundary: String = std::iter::once("----MakepadFormBoundary".to_string())
                .chain(entropy.iter().map(|b| format!("{b:02x}"))).collect();
            let escape = |s: &str| s.replace('\n', "%0A").replace('\r', "%0D").replace('"', "%22");
            let mut body = String::new();
            for (k, v) in fields {
                let v = v.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n");
                body += &format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{v}\r\n", escape(k));
            }
            body += &format!("--{boundary}--\r\n");
            (body.into_bytes(), format!("multipart/form-data; boundary={boundary}"))
        }
        "text/plain" => {
            let body: String = fields.iter().map(|(k, v)| format!("{k}={v}\r\n")).collect();
            (body.into_bytes(), "text/plain".into())
        }
        _ => (UrlSearchParams(fields.to_vec()).to_string().into_bytes(), "application/x-www-form-urlencoded".into()),
    }
}

fn button_mask(button: u8) -> u16 {
    match button { 0 => 1, 1 => 4, 2 => 2, b => 1u16.checked_shl(u32::from(b)).unwrap_or(0) }
}

impl PageSession {
    pub(crate) fn handle_input(&mut self, input: WebInputEvent, events: &mut Events) {
        let document = self.document;
        self.host.input.user_activation = matches!(input, WebInputEvent::MouseDown { .. } | WebInputEvent::MouseUp { .. })
            || matches!(&input, WebInputEvent::KeyDown { key, ctrl: false, meta: false, .. } if key != "Escape");
        self.host.event_dispatch_depth += 1;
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
            WebInputEvent::MouseDown {x,y,button,..} => {
                self.host.input.buttons |= button_mask(button);
                let node = self.pointer(Point::new(x,y),events);
                if self.document != document { return; }
                if let Some(n) = self.capture_target().or(node) {
                    let allowed = self.mouse(n,"pointerdown",true,true,button,events);
                    if self.document != document { return; }
                    let allowed = allowed && self.mouse(n,"mousedown",true,true,button,events);
                    if self.document != document { return; }
                    if button == 0 && allowed {
                        self.press(Some(n),events);
                        if self.document != document { return; }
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
                let node = self.element_at(point).map(|p| p.0).unwrap_or(self.host.page.doc);
                let init = EventInit {numbers:&[("deltaX",dx as f64),("deltaY",dy as f64),("clientX",x as f64),("clientY",y as f64)],..Default::default()};
                if self.fire(Some(node),"wheel","MouseEvent",true,true,init,events) && self.document == document {
                    self.wheel(point,dx,dy);
                    if let Some(p) = self.host.input.last_pointer { self.pointer(p,events); }
                    if self.document != document { return; }
                    self.fire(Some(node),"scroll","Event",false,false,Default::default(),events);
                }
            }
            WebInputEvent::KeyDown {ref key,ref code,shift,ctrl,alt,meta} |
            WebInputEvent::KeyUp {ref key,ref code,shift,ctrl,alt,meta} => {
                let down = matches!(input,WebInputEvent::KeyDown{..});
                let target = self.host.input.focus.unwrap_or(self.host.page.doc);
                let kc = legacy_key_code(key);
                let init = EventInit { strings:&[("key",key),("code",code)], numbers:&[("keyCode",kc),("which",kc)],
                    flags:&[("shiftKey",shift),("ctrlKey",ctrl),("altKey",alt),("metaKey",meta)],..Default::default() };
                let allowed = self.fire(Some(target),if down {"keydown"} else {"keyup"},"KeyboardEvent",true,true,init,events);
                if self.document == document && down && allowed && !ctrl && !meta { self.key(key,shift,events); }
            }
            WebInputEvent::TextInput {text} => self.type_text(&text,events),
            WebInputEvent::Resize {width,height,dpi} => {
                let previous = (self.host.viewport,self.host.dpi);
                self.resize(width,height,dpi);
                if previous != (self.host.viewport,self.host.dpi) {
                    self.fire(None,"resize","Event",false,false,Default::default(),events);
                    if self.document == document { self.notify_media(events); }
                }
            }
        }
        if self.document == document {
            self.host.input.user_activation = false;
            self.host.event_dispatch_depth -= 1;
        }
    }

    fn capture_target(&mut self) -> Option<NodeId> {
        let dom = &self.host.page.dom;
        self.host.input.capture = self.host.input.capture.filter(|&n| dom.is_connected(self.host.page.doc,n));
        self.host.input.capture
    }

    /// Undo the same ancestor maps as bounding_client_rect, including outside a capture target.
    fn local_point(&self,n: NodeId,mut p: Point) -> Option<Point> {
        let tree = &self.host.paint_tree;
        let index = tree.index_of(layout_id(n))?;
        let path: Vec<_> = std::iter::successors(Some(index),|&i| tree.nodes[i].parent).collect();
        if !path.iter().any(|&i| tree.is_viewport_fixed(i)) {
            p.x += tree.viewport_scroll.x; p.y += tree.viewport_scroll.y;
        }
        for i in path.into_iter().rev() {
            let sticky = tree.sticky_offset(i);
            p.x -= sticky.x; p.y -= sticky.y;
            if let Some(matrix) = tree.node_transform(i) {
                p = makepad_web_css::map_point(makepad_web_css::invert_affine(matrix)?,p);
            }
            if i != index && i != 0 {
                p.x += tree.nodes[i].scroll_offset.x; p.y += tree.nodes[i].scroll_offset.y;
            }
        }
        let rect = tree.nodes[index].border_box;
        Some(Point::new(p.x-rect.x,p.y-rect.y))
    }

    fn drag_range(&mut self,p: Point,events: &mut Events) {
        let Some((n,_)) = self.host.input.dragging_range else { return };
        let dom = &self.host.page.dom;
        let Some(data) = dom.element_data(n).filter(|e| is_range(e) && !is_disabled(dom,n)) else { return };
        let Some(local) = self.local_point(n,p) else { return };
        let Some(rect) = self.host.paint_tree.border_box(layout_id(n)) else { return };
        let radius = (rect.height * 0.5).clamp(6.,10.);
        let travel = rect.width - 2. * radius;
        let t = if travel > 0. { ((local.x-radius)/travel).clamp(0.,1.) as f64 } else { 0.5 };
        let params = range_params(data);
        let value = params.snap((1.-t)*params.min + t*params.max);
        if value != params.value(data) {
            self.set_value(n,value.to_string());
            self.fire(Some(n),"input","Event",true,false,Default::default(),events);
        }
    }

    fn mouse(&mut self,n: NodeId,kind: &str,bubbles: bool,cancelable: bool,button: u8,events: &mut Events) -> bool {
        let p = self.host.input.last_pointer.unwrap_or(Point::ZERO);
        let local = self.local_point(n,p).unwrap_or(p);
        let scroll = self.host.paint_tree.viewport_scroll;
        let motion = self.host.input.movement;
        let pointer = kind.starts_with("pointer");
        let button = if kind == "pointermove" { -1. } else { f64::from(button) };
        let mut numbers = vec![("clientX",p.x as f64),("clientY",p.y as f64),("button",button),
            ("buttons",self.host.input.buttons as f64),("pageX",(p.x+scroll.x) as f64),("pageY",(p.y+scroll.y) as f64),
            ("offsetX",local.x as f64),("offsetY",local.y as f64),("movementX",motion.x as f64),("movementY",motion.y as f64)];
        if pointer { numbers.push(("pointerId",1.)); }
        let init = EventInit {numbers:&numbers,strings:if pointer { &[("pointerType","mouse")] } else { &[] },
            flags:if pointer { &[("isPrimary",true)] } else { &[] },..Default::default()};
        self.fire(Some(n),kind,if pointer {"PointerEvent"} else {"MouseEvent"},bubbles,cancelable,init,events)
    }

    fn element_at(&self, point: Point) -> Option<(NodeId, CursorKind)> {
        let hit = hit_test(&self.host.paint_tree, point)?;
        let mut node = dom_node(hit.node, &self.host.owners)?;
        let dom = &self.host.page.dom;
        while dom.element_data(node).is_none() {
            node = dom.parent(node).or_else(|| dom.shadow_host(node))?;
        }
        Some((node, hit.cursor))
    }

    fn link_target(&self, node: NodeId) -> Option<Url> {
        let dom = &self.host.page.dom;
        let link = chain(dom, node).into_iter().find(|&n| dom.element_data(n).is_some_and(is_link))?;
        Url::parse_with_base(dom.get_attr(link, "href")?, &self.host.page.base).ok()
    }

    /// Follows the pointer: hover state, cursor and the address under it.
    /// Returns the element there.
    fn pointer(&mut self, point: Point, events: &mut Events) -> Option<NodeId> {
        self.host.input.movement = self.host.input.last_pointer.map_or(Point::ZERO,|p| Point::new(point.x-p.x,point.y-p.y));
        self.host.input.last_pointer = Some(point);
        let found = self.element_at(point);
        self.update_hover(found, events)
    }

    fn update_hover(&mut self, found: Option<(NodeId, CursorKind)>, events: &mut Events) -> Option<NodeId> {
        let document = self.document;
        let node = found.map(|(node, _)| node);
        let hover = node.map_or_else(Vec::new, |n| chain(&self.host.page.dom, n));
        if hover != self.host.input.hover {
            for &n in self.host.input.hover.iter().filter(|n| !hover.contains(n)) {
                self.host.page.dom.set_pseudo_state(n, PseudoState::HOVER, false);
            }
            for &n in hover.iter().filter(|n| !self.host.input.hover.contains(n)) {
                self.host.page.dom.set_pseudo_state(n, PseudoState::HOVER, true);
            }
            let previous = std::mem::replace(&mut self.host.input.hover,hover.clone());
            self.host.page.generation = Some(self.host.page.dom.generation());
            if let Some(&old) = previous.first() {
                self.mouse(old,"mouseout",true,false,0,events);
                if self.document != document { return None; }
            }
            for n in previous.iter().filter(|n| !hover.contains(n)) {
                self.mouse(*n,"mouseleave",false,false,0,events);
                if self.document != document { return None; }
            }
            if let Some(&new) = hover.first() {
                self.mouse(new,"mouseover",true,false,0,events);
                if self.document != document { return None; }
            }
            for n in hover.iter().rev().filter(|n| !previous.contains(n)) {
                self.mouse(*n,"mouseenter",false,false,0,events);
                if self.document != document { return None; }
            }
            self.host.dirty.style |= self.host.page.traits.hover;
        }
        let cursor = match found {
            Some((n, _)) if self.host.page.dom.element_data(n).is_some_and(is_text_control) => CursorKind::Text,
            Some((_, cursor)) => cursor,
            None => CursorKind::Default,
        };
        if cursor != self.host.input.cursor {
            self.host.input.cursor = cursor;
            page_event(events, PageEvent::CursorChanged(cursor));
        }
        let url = node.and_then(|n| self.link_target(n)).map(|u| u.to_string());
        if url != self.host.input.hovered_url {
            self.host.input.hovered_url = url.clone();
            events.push(RuntimeEvent::HoverUrlChanged(url));
        }
        node
    }

    fn set_active(&mut self, active: Vec<NodeId>) {
        if active == self.host.input.active {
            return;
        }
        for &n in &self.host.input.active {
            self.host.page.dom.set_pseudo_state(n, PseudoState::ACTIVE, false);
        }
        for &n in &active {
            self.host.page.dom.set_pseudo_state(n, PseudoState::ACTIVE, true);
        }
        // A button is drawn pressed whether or not a rule says so.
        let button = self.host.input.active.iter().chain(&active).any(|&n| {
            self.host.page.dom.element_data(n).is_some_and(|e| e.is_html("button") || e.is_html("input"))
        });
        self.host.dirty.layout |= button;
        self.host.dirty.style |= self.host.page.traits.active;
        self.host.input.active = active;
    }

    fn set_focus(&mut self, focus: Option<NodeId>, events: &mut Events) {
        let document = self.document;
        if focus == self.host.input.focus {
            return;
        }
        if let Some(old) = self.host.input.focus {
            self.host.page.dom.set_pseudo_state(old, PseudoState::FOCUS, false);
            self.fire(Some(old),"blur","Event",false,false,Default::default(),events);
            if self.document != document { return; }
            self.fire(Some(old),"focusout","Event",true,false,Default::default(),events);
            if self.document != document { return; }
        }
        self.host.input.caret = 0;
        if let Some(new) = focus {
            self.host.page.dom.set_pseudo_state(new, PseudoState::FOCUS, true);
            if self.host.page.dom.element_data(new).is_some_and(is_text_control) {
                self.host.input.caret = control_value(&self.host.page.dom, new).chars().count();
            }
        }
        self.host.input.focus = focus;
        if let Some(new) = focus {
            self.fire(Some(new),"focus","Event",false,false,Default::default(),events);
            if self.document != document { return; }
            self.fire(Some(new),"focusin","Event",true,false,Default::default(),events);
            if self.document != document { return; }
        }
        if self.host.page.traits.focus {
            self.host.dirty.style = true;
        } else {
            self.host.dirty.layout = true;
        }
    }

    fn press(&mut self, node: Option<NodeId>, events: &mut Events) {
        self.host.input.pressed = node;
        let active = node.map_or_else(Vec::new, |n| chain(&self.host.page.dom, n));
        self.set_active(active);
        let dom = &self.host.page.dom;
        let focus = node.and_then(|n| actor(dom, n)).and_then(|n| {
            if dom.element_data(n)?.is_html("label") {
                labelled_control(dom, self.host.page.doc, n)
            } else {
                Some(n)
            }
        });
        let focus = focus.filter(|&n| !is_disabled(dom, n));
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
        if !self.mouse(target,"click",true,true,0,events) || self.document != document { return; }
        let Some(actor) = actor(&self.host.page.dom, target) else { return };
        if self.host.page.dom.element_data(actor).is_some_and(|e| e.is_html("label")) {
            if let Some(control) = labelled_control(&self.host.page.dom, self.host.page.doc, actor) {
                self.activate(control, events);
            }
        } else {
            self.activate(actor, events);
        }
    }

    /// What a click, or Enter on the focused element, does.
    fn activate(&mut self, node: NodeId, events: &mut Events) {
        let Some(data) = self.host.page.dom.element_data(node) else { return };
        if is_link(data) {
            match self.link_target(node) {
                Some(url) if url.scheme() == "javascript" => {
                    console(events, "this engine runs no scripts yet".to_string());
                }
                Some(url) => self.navigate(url, false, events),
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
            if let Some(form) = form_owner(&self.host.page.dom, self.host.page.doc, node) {
                if self.fire(Some(form),"reset","Event",true,true,Default::default(),events) {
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

    fn control_changed(&mut self,node: NodeId,events: &mut Events) {
        let document = self.document;
        self.fire(Some(node),"input","Event",true,false,Default::default(),events);
        if self.document != document { return; }
        self.fire(Some(node),"change","Event",true,false,Default::default(),events);
    }

    /// Moves a select's choice by `step` options, round the end when `wrap`.
    fn step_select(&mut self, node: NodeId, step: isize, wrap: bool) {
        let options = options(&self.host.page.dom, node);
        let Some(current) = selected_option(&self.host.page.dom, node, &options) else { return };
        let count = options.len() as isize;
        let mut next = current as isize + step;
        next = if wrap { next.rem_euclid(count) } else { next.clamp(0, count - 1) };
        let value = options[next as usize].value.clone();
        if let Some(form) = self.host.page.dom.form_state_mut(node) {
            form.value = Some(value);
            self.host.dirty.style = true;
        }
    }

    /// Sends the form `control` belongs to.
    fn submit(&mut self, control: NodeId, submitter: Option<NodeId>, events: &mut Events) {
        let Some(form) = form_owner(&self.host.page.dom, self.host.page.doc, control) else { return };
        let user_activated = self.host.event_dispatch_depth > 0;
        self.execute_form_submit(form, submitter, true, user_activated, events);
    }

    /// Fires a cancelable `submit` at `form` whose `submitter` is the button.
    fn fire_submit(&mut self, form: NodeId, submitter: Option<NodeId>, events: &mut Events) -> bool {
        self.set_fuel(self.config.turn_ops_budget);
        let Some(js) = &mut self.js else { return true };
        let result = js.with_context(Some(&mut self.host), |cx| {
            let (target, event) = with_host(cx, |vm, h| fire_submit_event(vm, h, form, submitter))?;
            crate::events_js::dispatch(cx, target, event)
        });
        self.record_ops();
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
        let (dom, doc) = (&self.host.page.dom, self.host.page.doc);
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
        let action = submitter.and_then(|s| dom.get_attr(s, "formaction")).or_else(|| dom.get_attr(form, "action"));
        let action = match action.map(str::trim).filter(|a| !a.is_empty()) {
            Some(action) => Url::parse_with_base(action, &self.host.page.base),
            None => Ok(self.host.page.url.clone()),
        };
        let action = match action {
            Ok(url) if url.scheme() == "javascript" => return console(events, "this engine runs no scripts yet".to_string()),
            Ok(url) => url,
            Err(err) => return console(events, format!("the form's address is not usable: {err}")),
        };
        let params = form_fields(dom, doc, form, submitter);
        let mut job = if post {
            let (body, content_type) = form_body(&params.0, &enctype, self.config.random_bytes);
            NavFetchJob { method: "POST".into(), headers: vec![("Content-Type".into(), content_type)], body,
                ..self.host.page_nav(action) }
        } else {
            let target = Url::parse(crate::session::document_part(&action.to_string()))
                .and_then(|bare| Url::parse_with_base(&format!("?{params}"), &bare));
            match target {
                Ok(url) => self.host.page_nav(url),
                Err(err) => return console(events, format!("the form's address is not usable: {err}")),
            }
        };
        job.user_activated = user_activated;
        self.navigate_with(job, events);
    }

    /// Carries out what script asked of the page in its turn: a form
    /// submission, then a `<meta http-equiv="refresh">` once nothing loads.
    pub(crate) fn run_page_requests(&mut self, events: &mut Events) {
        if let Some(req) = self.host.page.pending_form_submit.take() {
            if self.host.page.dom.is_connected(self.host.page.doc, req.form) {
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

    fn key(&mut self, key: &str, shift: bool, events: &mut Events) {
        if let Some(focus) = self.host.input.focus {
            let Some(data) = self.host.page.dom.element_data(focus) else { return };
            if is_range(data) {
                if is_disabled(&self.host.page.dom,focus) { return; }
                let r = range_params(data);
                let old = r.value(data);
                let line = if r.step > 0. { r.step } else { (r.max*0.01-r.min*0.01).abs() };
                let page = (r.max*0.1-r.min*0.1).max(line);
                let next = match key {
                    "ArrowUp"|"ArrowRight" => old+line, "ArrowDown"|"ArrowLeft" => old-line,
                    "PageUp" => old+page, "PageDown" => old-page, "Home" => r.min, "End" => r.max, _ => return,
                };
                let v = r.snap(next);
                if v != old { self.set_value(focus,v.to_string()); self.control_changed(focus,events); }
                return;
            }
            if is_text_control(data) {
                let multiline = data.is_html("textarea");
                return self.edit_key(focus, key, multiline, events);
            }
            if data.is_html("select") && matches!(key, "ArrowUp" | "ArrowDown") {
                self.step_select(focus, if key == "ArrowUp" { -1 } else { 1 }, false);
                return self.control_changed(focus,events);
            }
            if matches!(key, "Enter" | " ") {
                return self.activate(focus, events);
            }
        }
        let page = self.host.paint_tree.viewport.height * PAGE_STEP;
        let at = self.host.paint_tree.viewport_scroll;
        let to = match key {
            "ArrowUp" => Point::new(at.x, at.y - LINE_STEP),
            "ArrowDown" => Point::new(at.x, at.y + LINE_STEP),
            "ArrowLeft" => Point::new(at.x - LINE_STEP, at.y),
            "ArrowRight" => Point::new(at.x + LINE_STEP, at.y),
            "PageUp" => Point::new(at.x, at.y - page),
            "PageDown" => Point::new(at.x, at.y + page),
            " " => Point::new(at.x, if shift { at.y - page } else { at.y + page }),
            "Home" => Point::new(at.x, 0.0),
            "End" => Point::new(at.x, self.host.paint_tree.content_size.height),
            _ => return,
        };
        self.scroll_viewport(to);
    }

    /// The text of the focused field, when it takes edits.
    fn editable(&self, node: NodeId) -> Option<String> {
        let data = self.host.page.dom.element_data(node)?;
        if !is_text_control(data) || data.attr("readonly").is_some() || is_disabled(&self.host.page.dom, node) {
            return None;
        }
        Some(control_value(&self.host.page.dom, node))
    }

    fn set_value(&mut self, node: NodeId, value: String) {
        if let Some(form) = self.host.page.dom.form_state_mut(node) {
            form.value = Some(value);
            self.host.dirty.layout = true;
        }
    }

    fn edit_key(&mut self, node: NodeId, key: &str, multiline: bool, events: &mut Events) {
        let length = control_value(&self.host.page.dom, node).chars().count();
        let caret = self.host.input.caret.min(length);
        let moved = match key {
            "ArrowLeft" => Some(caret.saturating_sub(1)),
            "ArrowRight" => Some((caret + 1).min(length)),
            "Home" => Some(0),
            "End" => Some(length),
            _ => None,
        };
        if let Some(moved) = moved {
            self.host.input.caret = moved;
            self.host.dirty.layout = true;
            return;
        }
        match key {
            "Backspace" | "Delete" => {
                let at = if key == "Backspace" { caret.checked_sub(1) } else { Some(caret) };
                let Some(at) = at.filter(|&at| at < length) else { return };
                if let Some(mut value) = self.editable(node) {
                    value.remove(byte_at(&value, at));
                    self.host.input.caret = at;
                    self.set_value(node, value);
                    let kind = if key == "Backspace" { "deleteContentBackward" } else { "deleteContentForward" };
                    self.fire(Some(node), "input", "InputEvent", true, false,
                        EventInit { strings: &[("inputType", kind)], ..Default::default() }, events);
                }
            }
            "Enter" if multiline => self.type_text("\n",events),
            "Enter" => {
                // Implicit submission goes through the form's first submit button.
                let (dom, doc) = (&self.host.page.dom, self.host.page.doc);
                let Some(form) = form_owner(dom, doc, node) else { return };
                let button = dom.descendants(doc).find(|&n| {
                    dom.element_data(n).is_some_and(is_submit_button) && form_owner(dom, doc, n) == Some(form)
                });
                if button.is_none_or(|b| !is_disabled(dom, b)) {
                    self.submit(node, button, events);
                }
            }
            _ => {}
        }
    }

    fn type_text(&mut self, text: &str, events: &mut Events) {
        let Some(node) = self.host.input.focus else { return };
        let Some(mut value) = self.editable(node) else { return };
        let Some(data) = self.host.page.dom.element_data(node) else { return };
        let multiline = data.is_html("textarea");
        let length = value.chars().count();
        let room = data
            .attr("maxlength")
            .and_then(|m| m.trim().parse::<usize>().ok())
            .map_or(usize::MAX, |max| max.saturating_sub(length));
        let typed: String = text.chars().filter(|&c| !c.is_control() || (multiline && c == '\n')).take(room).collect();
        if typed.is_empty() {
            return;
        }
        let caret = self.host.input.caret.min(length);
        value.insert_str(byte_at(&value, caret), &typed);
        self.host.input.caret = caret + typed.chars().count();
        self.set_value(node, value);
        self.fire(Some(node),"input","InputEvent",true,false,EventInit { strings:&[("data",&typed),("inputType","insertText")],..Default::default() },events);
    }

    fn scroll_viewport(&mut self, to: Point) {
        // The user's own scrolling wins over a position being restored.
        self.restore = None;
        self.host.scroll_to(None, to, false);
    }

    /// Scrolls the innermost box under the point that can move that way, else
    /// the viewport. Positive deltas scroll down and right.
    fn wheel(&mut self, point: Point, dx: f32, dy: f32) {
        let mut at = hit_test(&self.host.paint_tree, point).and_then(|hit| self.host.paint_tree.index_of(hit.node));
        while let Some(index) = at.filter(|&i| i != 0) {
            let node = &self.host.paint_tree.nodes[index];
            let scrolls = |o: Overflow| matches!(o, Overflow::Auto | Overflow::Scroll);
            let moves = |delta: f32, offset: f32, max: f32| (delta > 0.0 && offset < max) || (delta < 0.0 && offset > 0.0);
            let (offset, max) = (node.scroll_offset, node.max_scroll());
            let across = scrolls(node.style.box_style.overflow_x) && moves(dx, offset.x, max.x);
            let down = scrolls(node.style.box_style.overflow_y) && moves(dy, offset.y, max.y);
            if let Some(id) = node.id.filter(|_| across || down) {
                let to = Point::new(
                    offset.x + if across { dx } else { 0.0 },
                    offset.y + if down { dy } else { 0.0 },
                );
                self.restore = None;
                self.host.scroll_to(Some(id), to, false);
                return;
            }
            at = node.parent;
        }
        let from = self.host.paint_tree.viewport_scroll;
        self.scroll_viewport(Point::new(from.x + dx, from.y + dy));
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
