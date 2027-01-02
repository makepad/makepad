#![forbid(unsafe_code)]
//! Keys for [`PageSession`]: `keydown` / `keypress` / `keyup` with their legacy codes, the
//! text a key types, caret and edit keys in text controls, range and select steps, and
//! keyboard scrolling.

use super::*;

/// Access keys use Alt+Shift and one printable character. Multi-character
/// bindings and whitespace do not get a shortcut.
pub(crate) fn access_key(value: &str) -> Option<char> {
    let mut chars = value.chars();
    let key = chars.next()?;
    (chars.next().is_none() && !key.is_control() && !key.is_whitespace()).then(|| key.to_ascii_uppercase())
}

/// The legacy `keyCode` / `which` of a key, as pages still test (`e.keyCode === 13`).
pub(super) fn legacy_key_code(key: &str) -> f64 {
    let code = match key {
        "Enter" => 13, "Escape" => 27, "Backspace" => 8, "Tab" => 9, " " => 32, "ArrowLeft" => 37, "ArrowUp" => 38,
        "ArrowRight" => 39, "ArrowDown" => 40, "Delete" => 46, "Shift" => 16, "Control" => 17, "Alt" => 18,
        "Meta" => 91, "PageUp" => 33, "PageDown" => 34, "End" => 35, "Home" => 36,
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => k.as_bytes()[0].to_ascii_uppercase(),
        _ => 0,
    };
    f64::from(code)
}

impl PageSession {
    /// Where keys go: the focused element, else the body of the document last pressed in.
    fn key_target(&self) -> NodeId {
        let dom = &self.host.page.dom;
        let doc = self.host.input.key_doc.filter(|&d| self.host.is_active_doc(d)).unwrap_or(self.host.page.doc);
        let root = dom.document_element(doc);
        let body = root.and_then(|root| dom.children(root).find(|&n| dom.is_element(n, Namespace::Html, "body") || dom.is_element(n, Namespace::Html, "frameset")));
        self.host.input.focus.or(body).or(root).unwrap_or(doc)
    }

    /// A key press or release, or the text it typed.
    pub(super) fn key_input(&mut self, input: &WebInputEvent, events: &mut Events) {
        let document = self.document;
        match *input {
            WebInputEvent::KeyDown {ref key,ref code,shift,ctrl,alt,meta} |
            WebInputEvent::KeyUp {ref key,ref code,shift,ctrl,alt,meta} => {
                let down = matches!(input,WebInputEvent::KeyDown{..});
                let target = self.key_target();
                let kc = legacy_key_code(key);
                let flags = [("shiftKey",shift),("ctrlKey",ctrl),("altKey",alt),("metaKey",meta)];
                let init = EventInit { strings:&[("key",key),("code",code)], numbers:&[("keyCode",kc),("which",kc)],
                    flags:&flags,..Default::default() };
                if down { self.host.input.suppress_text = false; self.host.input.suppress_newline = false; }
                // A key that is no shortcut or bare modifier brings the focus ring up.
                if down && !ctrl && !meta && !matches!(key.as_str(), "Shift" | "Control" | "Alt" | "Meta") {
                    show_focus_ring(&mut self.host);
                }
                let mut allowed = self.fire_node(target,if down {"keydown"} else {"keyup"},"KeyboardEvent",true,true,init,events);
                if self.document == document && down && allowed && alt && shift && !ctrl && !meta
                    && access_key(key).is_some_and(|key| self.invoke_access_key(key, events)) {
                    self.host.input.suppress_text = true;
                    return;
                }
                // The legacy `keypress` of a key that makes a character (UI Events §A.1.2).
                let printable = key == "Enter" || key.chars().count() == 1;
                if self.document == document && down && allowed && printable && !ctrl && !meta {
                    let char_code = if key == "Enter" { 13.0 } else { f64::from(key.chars().next().map_or(0, u32::from)) };
                    let target = self.key_target();
                    let init = EventInit { strings:&[("key",key),("code",code)],
                        numbers:&[("charCode",char_code),("keyCode",char_code),("which",char_code)], flags:&flags,..Default::default() };
                    allowed = self.fire_node(target,"keypress","KeyboardEvent",true,true,init,events);
                }
                if down && !allowed && printable { self.host.input.suppress_text = true; }
                if self.document == document && down && allowed {
                    let field = self.host.input.focus.filter(|&n| self.host.page.dom.element_data(n).is_some_and(is_text_control));
                    if let Some(node) = field.filter(|_| (ctrl || meta) && !alt && key.eq_ignore_ascii_case("a")) {
                        let value = control_value(&self.host.page.dom, node);
                        select_text(&mut self.host, node, &value, 0, value.encode_utf16().count());
                        show_control(&mut self.host, node);
                        self.fire_node(node, "select", "Event", true, false, Default::default(), events);
                    } else if !self.edit_key_down(key,shift,ctrl,alt,meta,events) && !ctrl && !meta {
                        self.key(key,shift,events);
                    }
                }
            }
            WebInputEvent::TextInput {ref text} => {
                let paired_return = std::mem::take(&mut self.host.input.suppress_newline) && matches!(text.as_str(), "\r" | "\n" | "\r\n");
                if !std::mem::take(&mut self.host.input.suppress_text) && !paired_return && !self.edit_text(text,events) { self.type_text(text,events) }
            }
            _ => {}
        }
    }

    /// Resolve on the shortcut, so edits, removals and disabled controls
    /// take effect immediately without maintaining a parallel key map.
    fn invoke_access_key(&mut self, key: char, events: &mut Events) -> bool {
        let doc = self.host.owner_document(self.key_target());
        let dom = &self.host.page.dom;
        let found = dom.descendants(doc).find_map(|node| {
            let el = dom.element_data(node)?;
            if el.ns != Namespace::Html || access_key(el.attr("accesskey")?) != Some(key) { return None; }
            let target = if el.is_html("label") { labelled_control(dom, doc, node)? } else { node };
            crate::focus_js::is_focusable(&self.host, target).then_some(target)
        });
        let Some(node) = found else { return false };
        let document = self.document;
        self.set_focus(Some(node), events);
        if self.document == document && self.host.input.focus == Some(node)
            && self.fire_node(node, "click", "MouseEvent", true, true, Default::default(), events)
            && self.document == document && self.host.is_in_active_doc(node) && !is_disabled(&self.host.page.dom, node) {
            self.activate(node, events);
        }
        true
    }

    /// Moves a select's choice by `step` options, round the end when `wrap`.
    pub(super) fn step_select(&mut self, node: NodeId, step: isize, wrap: bool) {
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

    fn key(&mut self, key: &str, shift: bool, events: &mut Events) {
        if key == "Tab" { return self.tab_focus(shift, events); }
        if self.host.input.carousel.focused_pseudo.is_some() && self.carousel_key(key) { return; }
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
                return self.edit_key(focus, key, multiline, shift, events);
            }
            if is_list_box(data) {
                if !self.list_box_key(focus, key, events) && key != " " { self.scroll_by_key(key, shift); }
                return;
            }
            if data.is_html("select") && matches!(key, "ArrowUp" | "ArrowDown") {
                self.step_select(focus, if key == "ArrowUp" { -1 } else { 1 }, false);
                return self.control_changed(focus,events);
            }
            let controls = || ["button", "input", "select", "summary"].iter().any(|name| data.is_html(name));
            if key == "Enter" || (key == " " && controls()) {
                return self.activate(focus, events);
            }
        }
        self.scroll_by_key(key, shift);
    }

    /// The boxes that scroll around `node` in its document, innermost first.
    pub(super) fn scrollers_around(&self, node: NodeId) -> Vec<NodeId> {
        let Some(styles) = self.host.holder_styles(node) else { return Vec::new() };
        self.flat_ancestors(node).filter(|n| styles.elements.get(n).is_some_and(|s| s.box_style.is_scroll_container())).collect()
    }

    fn flat_ancestors(&self, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(node), |&n| crate::shadow_js::flat_tree_parent(&self.host.page.dom, &self.host.shadow, n))
    }

    /// Scrolls what the focused element is in, else what was around the last press, else the
    /// document pressed in, and the documents outside it once it is at its end.
    fn scroll_by_key(&mut self, key: &str, shift: bool) {
        use crate::scroll_snap::{Intent, LINE_STEP};
        let (axis, forward, intent) = match key {
            "ArrowLeft" | "ArrowRight" => (0, key == "ArrowRight", Intent::Line),
            "ArrowUp" | "ArrowDown" => (1, key == "ArrowDown", Intent::Line),
            "PageUp" | "PageDown" => (1, key == "PageDown", Intent::Page),
            " " => (1, !shift, Intent::Page),
            "Home" | "End" => (1, key == "End", Intent::End),
            _ => return,
        };
        let input = &self.host.input;
        let start = match input.focus {
            Some(focus) => self.flat_ancestors(focus).find(|&n| self.host.has_box(n)),
            None => input.key_scrollers.iter().copied().find(|&n| self.host.has_box(n)),
        };
        let mut from = start.map(layout_id);
        let mut frame = match start {
            Some(node) => self.node_frame(node),
            None => input.key_doc.and_then(|doc| self.host.frames.frame_of_doc(doc)),
        };
        let way = |by: f32| if axis == 0 { Point::new(by, 0.0) } else { Point::new(0.0, by) };
        let distance = |tree: &makepad_web_layout::PaintableTree, port| {
            let by = match intent {
                Intent::Line => LINE_STEP,
                Intent::Page => crate::scroll::page_step(tree, port, axis).unwrap_or(0.0),
                _ => f32::MAX,
            };
            way(if forward { by } else { -by })
        };
        let mut probe = makepad_web_paint::WheelDelta::new(way(if forward { 1.0 } else { -1.0 }));
        for _ in 0..=crate::frames::MAX_IFRAME_DEPTH {
            let scrolled = self.host.in_document(frame, |h| {
                h.interrupt_scrolls(from);
                let (port, _) = crate::scroll::ScrollChain::new(h, from).next(&h.paint_tree, &mut probe, None)?;
                h.key_scroll(port, distance(&h.paint_tree, port), intent);
                Some(())
            });
            if scrolled.flatten().is_some() {
                self.restore = None;
                return;
            }
            let Some(iframe) = frame.filter(|_| probe.remaining() != Point::ZERO) else { return };
            from = Some(layout_id(iframe));
            frame = self.parent_frame(iframe);
        }
    }

    /// The text of the focused field, when it takes edits.
    fn editable(&self, node: NodeId) -> Option<String> {
        let data = self.host.page.dom.element_data(node)?;
        if !is_text_control(data) || data.attr("readonly").is_some() || is_disabled(&self.host.page.dom, node) {
            return None;
        }
        Some(control_value(&self.host.page.dom, node))
    }

    pub(crate) fn set_value(&mut self, node: NodeId, value: String) {
        let synced = self.host.page.generation == Some(self.host.page.dom.generation());
        if let Some(form) = self.host.page.dom.form_state_mut(node) {
            form.value = Some(value);
            if synced { self.host.sync_dom_generation(); }
            show_control(&mut self.host, node);
        }
    }

    fn edit_key(&mut self, node: NodeId, key: &str, multiline: bool, shift: bool, events: &mut Events) {
        let value = control_value(&self.host.page.dom, node);
        let (anchor, focus) = text_selection(&self.host, node, &value);
        let at = byte_at16(&value, focus);
        let prev = focus - value[..at].chars().next_back().map_or(0, char::len_utf16);
        let next = focus + value[at..].chars().next().map_or(0, char::len_utf16);
        let moved = match key {
            "ArrowLeft" if !shift && anchor != focus => Some(anchor.min(focus)),
            "ArrowRight" if !shift && anchor != focus => Some(anchor.max(focus)),
            "ArrowLeft" => Some(prev),
            "ArrowRight" => Some(next),
            "Home" => Some(if multiline { value[..at].rsplit_once('\n').map_or(0, |(s, _)| s.encode_utf16().count() + 1) } else { 0 }),
            "End" => Some(focus + value[at..].split('\n').next().unwrap_or("").encode_utf16().count()),
            _ => None,
        };
        if let Some(moved) = moved {
            select_text(&mut self.host, node, &value, if shift { anchor } else { moved }, moved);
            show_control(&mut self.host, node);
            return;
        }
        match key {
            "Backspace" | "Delete" => {
                let kind = if key == "Backspace" { "deleteContentBackward" } else { "deleteContentForward" };
                if self.editable(node).is_none() || !self.before_input(node, kind, None, events) { return; }
                let Some(mut value) = self.editable(node).filter(|_| self.host.input.focus == Some(node)) else { return };
                let (a, b) = text_selection(&self.host, node, &value);
                if a == b {
                    let at = byte_at16(&value, b);
                    let other = if key == "Backspace" {
                        b - value[..at].chars().next_back().map_or(0, char::len_utf16)
                    } else { b + value[at..].chars().next().map_or(0, char::len_utf16) };
                    if a == other { return; }
                    select_text(&mut self.host, node, &value, a, other);
                }
                replace_selection(&mut self.host, node, &mut value, "");
                self.set_value(node, value);
                self.fire_node(node, "input", "InputEvent", true, false,
                    EventInit { strings: &[("inputType", kind)], ..Default::default() }, events);
                self.show_typed(node);
            }
            "Enter" if multiline => {
                self.type_text("\n", events);
                self.host.input.suppress_newline = true;
            }
            "Enter" => {
                // Implicit submission goes through the form's first submit button.
                let (dom, doc) = (&self.host.page.dom, self.host.page.dom.subtree_root(node));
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

    pub(crate) fn type_text(&mut self, text: &str, events: &mut Events) {
        self.insert_control_text(text, "insertText", events);
    }

    pub(crate) fn insert_control_text(&mut self, text: &str, kind: &str, events: &mut Events) {
        let Some(node) = self.host.input.focus else { return };
        let Some(value) = self.editable(node) else { return };
        let Some(data) = self.host.page.dom.element_data(node) else { return };
        let multiline = data.is_html("textarea");
        let (a, b) = text_selection(&self.host, node, &value);
        let length = value.encode_utf16().count() - a.abs_diff(b);
        let mut room = data
            .attr("maxlength")
            .and_then(|m| m.trim().parse::<usize>().ok())
            .map_or(usize::MAX, |max| max.saturating_sub(length));
        let typed: String = text.chars().filter(|&c| !c.is_control() || (multiline && c == '\n')).take_while(|c| {
            if let Some(rest) = room.checked_sub(c.len_utf16()) { room = rest; true } else { false }
        }).collect();
        if typed.is_empty() || !self.before_input(node, kind, Some(&typed), events) {
            return;
        }
        let Some(mut value) = self.editable(node).filter(|_| self.host.input.focus == Some(node)) else { return };
        replace_selection(&mut self.host, node, &mut value, &typed);
        self.set_value(node, value);
        self.fire_node(node,"input","InputEvent",true,false,EventInit { strings:&[("data",&typed),("inputType",kind)],..Default::default() },events);
        self.show_typed(node);
    }

    /// A field of one line shows all of itself to who types in it.
    fn show_typed(&mut self, node: NodeId) {
        if self.host.input.focus == Some(node) && self.host.page.dom.element_data(node).is_some_and(|e| e.is_html("input")) {
            crate::cssom_runtime::show_typed_field(&mut self.host, node);
        }
    }

    /// The cancelable `beforeinput` before an edit of a text control (Input Events 2 §4.4);
    /// false when the page canceled it or left the document.
    fn before_input(&mut self, node: NodeId, kind: &str, data: Option<&str>, events: &mut Events) -> bool {
        if !self.host.events.has_any_listener(&self.host.page.dom, node, "beforeinput") { return true; }
        let document = self.document;
        let strings = [("inputType", kind), ("data", data.unwrap_or(""))];
        let init = EventInit { strings: &strings[..if data.is_some() { 2 } else { 1 }], ..Default::default() };
        self.fire_node(node, "beforeinput", "InputEvent", true, true, init, events) && self.document == document
    }
}
