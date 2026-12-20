#![forbid(unsafe_code)]
//! `document.execCommand` and `queryCommand*` over the editing model in `editable.rs`: text and
//! markup insertion, inline formatting (`bold`, `italic`, `underline`, `strikeThrough`),
//! deletion, breaks, `selectAll`, `undo`/`redo` and the clipboard commands; plus the paste
//! sanitiser (no scripts, styles, frames, plugins, `on*` handlers or `javascript:` URLs).
//!
//! The user's side lives here too: keys, typed text, presses and IME composition become edits
//! with their `beforeinput`.
//!
//! A command fires `input` (never `beforeinput`, as in browsers). Formatting a selection costs
//! one walk of the host's leaves and a split per boundary; history replays just the affected edits.
use crate::editable::{self, anchor_focus, block_of, boundary, byte_at16, caret_in, document_element, editing_host,
    input_event, new_elem, new_text, ordered, put, run_op, select, simple_event, split_at, take,
    user_edit, word_at, caret_at, moved, CompositionState, EditOp, EditableMode, InputInit};
use crate::session::{Events, PageSession};
use crate::form_build::{control_value, is_text_control, replace_selection, select_text, show_control, text_selection};
use makepad_web_types::WebInputEvent;
use crate::js_host::{host_parts, with_host, WebHost};
use crate::ranges::{compare, length, Point};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::JsContext;
use makepad_web_dom::{Dom, HtmlParser, NodeId};
use std::cmp::Ordering;

/// The inline marks: bit, the tag a wrap uses, the tags that count, the command.
pub(crate) const MARKS: [(u8, &str, &[&str], &str); 4] = [
    (1, "strong", &["strong", "b"], "bold"),
    (2, "em", &["em", "i"], "italic"),
    (4, "u", &["u"], "underline"),
    (8, "s", &["s", "strike", "del"], "strikethrough"),
];
const SUPPORTED: [&str; 18] = ["inserttext", "inserthtml", "bold", "italic", "underline", "strikethrough", "delete",
    "forwarddelete", "insertlinebreak", "insertparagraph", "selectall", "undo", "redo", "copy", "cut", "paste",
    "removeformat", "unlink"];
/// Elements a paste never brings in.
const DROPPED: [&str; 11] = ["script", "style", "iframe", "object", "embed", "frame", "frameset", "link", "meta", "base", "template"];
const URL_ATTRS: [&str; 6] = ["href", "src", "action", "formaction", "xlink:href", "poster"];

fn mark_bit(name: &str) -> Option<usize> { MARKS.iter().position(|m| m.3 == name) }

/// The nearest element around `n` inside `host` that carries mark `i`.
fn mark_of(dom: &Dom, host: NodeId, n: NodeId, i: usize) -> Option<NodeId> {
    let mut cur = n;
    while cur != host {
        if dom.element_data(cur).is_some_and(|e| MARKS[i].2.contains(&e.tag.as_str())) { return Some(cur); }
        cur = dom.parent(cur)?;
    }
    None
}

use crate::editable::is_text;

/// The non-empty text nodes of `host` the range `s..e` touches.
fn texts_in(dom: &Dom, host: NodeId, s: Point, e: Point) -> Vec<NodeId> {
    dom.descendants(host).filter(|&t| is_text(dom, t) && length(dom, t) > 0
        && compare(dom, Point::new(t, 0), e) == Ordering::Less
        && compare(dom, Point::new(t, length(dom, t)), s) == Ordering::Greater).collect()
}

/// Types `text` at `p` with the pending marks: leaves the marks around the caret it toggles
/// off, wraps the text in those it toggles on.
pub(crate) fn insert_marked(vm: &mut Vm, h: &mut WebHost, host: NodeId, mut p: Point, text: &str, marks: u8) -> JsResult<Point> {
    let mut wraps = Vec::new();
    for (i, m) in MARKS.iter().enumerate() {
        if marks & m.0 == 0 { continue; }
        let Some(mark) = mark_of(&h.page.dom, host, p.node, i) else { wraps.push(m.1); continue };
        let (parent, idx) = boundary(vm, h, p)?;
        let right = split_at(vm, h, mark, parent, idx)?;
        let outer = h.page.dom.parent(mark).unwrap_or(host);
        let mut at = editable::index(&h.page.dom, mark) + 1;
        if !has_text(&h.page.dom, right) { take(h, right); }
        if !has_text(&h.page.dom, mark) { take(h, mark); at -= 1; }
        p = Point::new(outer, at);
    }
    let t = new_text(vm, h, text)?;
    let mut node = t;
    for tag in wraps {
        let el = new_elem(vm, h, tag)?;
        put(h, el, node, None);
        node = el;
    }
    let (parent, idx) = boundary(vm, h, editable::text_point(&h.page.dom, p))?;
    let before = h.page.dom.children(parent).nth(idx);
    put(h, parent, node, before);
    Ok(Point::new(t, length(&h.page.dom, t)))
}
fn has_text(dom: &Dom, n: NodeId) -> bool {
    dom.descendants(n).any(|d| is_text(dom, d) && length(dom, d) > 0 || dom.element_data(d).is_some_and(|e| e.is_html("br") || e.is_html("img")))
}

/// Toggles mark `bit`: on the pending marks for a caret, on the selected text otherwise.
pub(crate) fn format(vm: &mut Vm, h: &mut WebHost, host: NodeId, bit: u8) -> JsResult<bool> {
    let Some(i) = MARKS.iter().position(|m| m.0 == bit) else { return Ok(false) };
    let (a, f) = caret_in(vm, h, host);
    if a == f {
        h.sub.edit.st.pending_marks ^= bit;
        return Ok(false);
    }
    let (mut s, mut e) = if compare(&h.page.dom, a, f) == Ordering::Greater { (f, a) } else { (a, f) };
    let dom = &h.page.dom;
    if is_text(dom, s.node) && s.offset > 0 && s.offset < length(dom, s.node) {
        let (parent, idx) = boundary(vm, h, s)?;
        let tail = h.page.dom.children(parent).nth(idx).unwrap();
        if e.node == s.node { e = Point::new(tail, e.offset - s.offset); }
        s = Point::new(tail, 0);
    }
    if is_text(&h.page.dom, e.node) && e.offset > 0 && e.offset < length(&h.page.dom, e.node) { boundary(vm, h, e)?; }
    let texts = texts_in(&h.page.dom, host, s, e);
    if texts.is_empty() { return Ok(false); }
    let all = texts.iter().all(|&t| mark_of(&h.page.dom, host, t, i).is_some());
    for &t in &texts {
        match mark_of(&h.page.dom, host, t, i) {
            Some(mark) if all => {
                let parent = h.page.dom.parent(t).unwrap();
                let right = split_at(vm, h, mark, parent, editable::index(&h.page.dom, t) + 1)?;
                let parent = h.page.dom.parent(t).unwrap();
                let mid = split_at(vm, h, mark, parent, editable::index(&h.page.dom, t))?;
                for side in [right, mark] { if !has_text(&h.page.dom, side) { take(h, side); } }
                let kids: Vec<NodeId> = h.page.dom.children(mid).collect();
                let outer = h.page.dom.parent(mid).unwrap();
                for k in kids { put(h, outer, k, Some(mid)); }
                take(h, mid);
            }
            Some(_) => {}
            None => {
                let el = new_elem(vm, h, MARKS[i].1)?;
                let parent = h.page.dom.parent(t).unwrap();
                put(h, parent, el, Some(t));
                put(h, el, t, None);
            }
        }
    }
    let (first, last) = (texts[0], *texts.last().unwrap());
    let end = Point::new(last, length(&h.page.dom, last));
    select(vm, h, Point::new(first, 0), end);
    h.dirty.layout = true;
    Ok(true)
}

/// Whether mark `i` is on at the selection (for a caret, after the pending toggles).
fn mark_state(h: &WebHost, i: usize) -> bool {
    let Some((a, f)) = anchor_focus(h) else { return false };
    let Some((host, _)) = editable::editing_host(h, f.node) else { return false };
    let dom = &h.page.dom;
    if a == f {
        let p = editable::text_point(dom, f);
        let on = mark_of(dom, host, p.node, i).is_some();
        return on != (h.sub.edit.st.pending_marks & MARKS[i].0 != 0);
    }
    let (s, e) = if compare(dom, a, f) == Ordering::Greater { (f, a) } else { (a, f) };
    let texts = texts_in(dom, host, s, e);
    !texts.is_empty() && texts.iter().all(|&t| mark_of(dom, host, t, i).is_some())
}

/// Removes what may run or load from a parsed fragment.
fn sanitize(dom: &mut Dom, root: NodeId) {
    let nodes: Vec<NodeId> = dom.descendants(root).collect();
    for n in nodes {
        let Some(e) = dom.element_data(n) else { continue };
        if dom.parent(n).is_none() { continue; }
        if DROPPED.contains(&e.tag.to_ascii_lowercase().as_str()) {
            let parent = dom.parent(n).unwrap();
            if dom.remove_child(parent, n).is_ok() { dom.free_subtree(n); }
            continue;
        }
        let bad: Vec<String> = e.attrs.iter().filter(|a| {
            let name = a.name.to_ascii_lowercase();
            let url: String = a.value.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect::<String>().to_ascii_lowercase();
            name.starts_with("on") || name == "srcdoc"
                || URL_ATTRS.contains(&name.as_str()) && (url.starts_with("javascript:") || url.starts_with("vbscript:") || url.starts_with("data:text/html"))
        }).map(|a| a.name.clone()).collect();
        for name in bad { dom.remove_attr(n, &name); }
    }
}

/// `markup` parsed for `host` and sanitised, as a fragment the caller frees.
pub(crate) fn sanitized_fragment(vm: &mut Vm, h: &mut WebHost, host: NodeId, markup: &str) -> JsResult<NodeId> {
    let (tag, ns) = h.page.dom.element_data(host).map(|e| (e.tag.clone(), e.ns)).unwrap_or_else(|| ("div".into(), makepad_web_dom::Namespace::Html));
    let frag = HtmlParser::parse_fragment_bounded(&mut h.page.dom, &tag, ns, markup, h.config.max_dom_nodes)
        .ok_or_else(|| vm.range_error("DOM node limit exceeded"))?;
    sanitize(&mut h.page.dom, frag);
    Ok(frag)
}
/// The text of sanitised `markup`.
pub(crate) fn markup_text(vm: &mut Vm, h: &mut WebHost, host: NodeId, markup: &str) -> JsResult<String> {
    let frag = sanitized_fragment(vm, h, host, markup)?;
    let text = h.page.dom.text_content(frag);
    h.page.dom.free_subtree(frag);
    Ok(text)
}
/// `markup` sanitised, as markup.
pub(crate) fn sanitize_html(vm: &mut Vm, h: &mut WebHost, markup: &str) -> JsResult<String> {
    let dom = &h.page.dom;
    let body = dom.descendants(h.page.doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("body"))).unwrap_or(h.page.doc);
    let frag = sanitized_fragment(vm, h, body, markup)?;
    let out = h.page.dom.serialize_children(frag);
    h.page.dom.free_subtree(frag);
    Ok(out)
}

/// Selects all of `host`, else the document's body.
pub(crate) fn select_all(cx: &mut JsContext, host: Option<NodeId>) -> JsResult<bool> {
    with_host(cx, |vm, h| {
        let dom = &h.page.dom;
        let doc = crate::ranges::selection_doc(h);
        let root = host.or_else(|| dom.descendants(doc).find(|&n| dom.element_data(n).is_some_and(|e| e.is_html("body"))))
            .unwrap_or(doc);
        let (a, f) = (Point::new(root, 0), Point::new(root, length(dom, root)));
        select(vm, h, a, f);
        Ok(())
    })?;
    editable::simple_event(cx, None, "selectionchange", "Event", None)
}

/// The editing host a command acts on: the selection's, else the focused one.
fn target(h: &WebHost) -> Option<(NodeId, EditableMode)> {
    anchor_focus(h).and_then(|(_, f)| editable::editing_host(h, f.node))
        .or_else(|| h.input.focus.and_then(|n| editable::editing_host(h, n)))
}

/// `document.execCommand(name, _, value)`: whether the command ran.
pub(crate) fn exec_command(cx: &mut JsContext, name: &str, value: &str) -> JsResult<bool> {
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "copy" | "cut" => return crate::clipboard_js::exec_clipboard(cx, &name),
        "paste" => return Ok(false),
        "selectall" => {
            let host = with_host(cx, |_, h| Ok(target(h).map(|(n, _)| n)))?;
            return select_all(cx, host);
        }
        _ => {}
    }
    if matches!(name.as_str(), "undo" | "redo") {
        let control = with_host(cx, |_, h| Ok(h.input.focus.filter(|&n| writable(h, n)
            && h.owner_document(n) == crate::ranges::selection_doc(h))))?;
        if let Some(node) = control { return field_history(cx, node, name == "undo", false); }
    }
    let Some((host, mode)) = with_host(cx, |_, h| Ok(target(h)))? else { return Ok(false) };
    let (op, kind) = match name.as_str() {
        "inserttext" => (EditOp::Text(value), "insertText"),
        "inserthtml" => (EditOp::Html(value), "insertFromPaste"),
        "delete" => (EditOp::Delete { forward: false, word: false }, "deleteContentBackward"),
        "forwarddelete" => (EditOp::Delete { forward: true, word: false }, "deleteContentForward"),
        "insertlinebreak" => (EditOp::LineBreak, "insertLineBreak"),
        "insertparagraph" => (EditOp::Paragraph, "insertParagraph"),
        "undo" => (EditOp::Undo, "historyUndo"),
        "redo" => (EditOp::Redo, "historyRedo"),
        other => match mark_bit(other) {
            Some(i) if mode == EditableMode::True => {
                let kinds = ["formatBold", "formatItalic", "formatUnderline", "formatStrikeThrough"];
                (EditOp::Format(MARKS[i].0), kinds[i])
            }
            _ => return Ok(false),
        },
    };
    let data = matches!(op, EditOp::Text(_)).then_some(value);
    editable::run_op(cx, host, mode, op, Some(&InputInit::new(kind, data)))?;
    Ok(true)
}

pub(crate) fn query_supported(name: &str) -> bool { SUPPORTED.contains(&name.to_ascii_lowercase().as_str()) }

pub(crate) fn query_enabled(h: &WebHost, name: &str) -> bool {
    match name.to_ascii_lowercase().as_str() {
        "selectall" => true,
        "copy" | "cut" => anchor_focus(h).is_some_and(|(a, f)| a != f),
        "paste" => false,
        other => query_supported(other) && target(h).is_some(),
    }
}

pub(crate) fn query_state(h: &WebHost, name: &str) -> bool {
    mark_bit(&name.to_ascii_lowercase()).is_some_and(|i| mark_state(h, i))
}

/// The block a caret is in, for `queryCommandValue("formatBlock")`.
pub(crate) fn query_value(h: &WebHost, name: &str) -> String {
    if mark_bit(&name.to_ascii_lowercase()).is_some() { return query_state(h, name).to_string(); }
    if !name.eq_ignore_ascii_case("formatblock") { return String::new(); }
    let Some((host, _)) = target(h) else { return String::new() };
    let Some((_, f)) = anchor_focus(h) else { return String::new() };
    let b = block_of(&h.page.dom, host, f.node);
    if b == host { return String::new(); }
    h.page.dom.element_data(b).map_or(String::new(), |e| e.tag.clone())
}

// ----- the user's keys, text, presses and composition -----

impl PageSession {
    /// Runs `f` in the document's JS context, with the selection of the document the focus is
    /// in, then the microtask checkpoint and host actions.
    pub(crate) fn run_edit<R>(&mut self, events: &mut Events, f: impl FnOnce(&mut JsContext) -> JsResult<R>) -> Option<R> {
        self.set_fuel(self.config.turn_ops_budget);
        let focus = self.host.input.focus.filter(|&n| self.host.is_in_active_doc(n));
        let doc = focus.map_or(self.host.page.doc, |n| self.host.page.dom.composed_root(n));
        let was = crate::ranges::enter_selection(&mut self.host, doc);
        let result = self.js.as_mut()?.with_context(Some(&mut self.host), f);
        crate::ranges::enter_selection(&mut self.host, was);
        self.record_ops();
        let out = match result { Ok(v) => Some(v), Err(e) => { self.report_error(e); None } };
        self.microtasks(events);
        self.after_turn(events);
        out
    }

    /// The editing host the focus is in.
    pub(crate) fn focused_host(&self) -> Option<(NodeId, EditableMode)> {
        let h = &self.host;
        let focus = h.input.focus.or_else(|| h.sub.edit.design_docs.contains(&h.page.doc).then(|| document_element(&h.page.dom, h.page.doc)).flatten())?;
        if h.page.dom.element_data(focus).is_some_and(crate::form_build::is_text_control) { return None; }
        editing_host(h, focus)
    }

    /// A key pressed with an editing host focused; whether editing took it.
    pub(crate) fn edit_key_down(&mut self, key: &str, shift: bool, ctrl: bool, alt: bool, meta: bool, events: &mut Events) -> bool {
        if self.composition_preedit().is_some() { return true; }
        if !ctrl && !meta && self.top_layer_key(key, shift, events) { return true; }
        let cmd = ctrl || meta;
        if let Some(node) = self.host.input.focus.filter(|&n| self.host.page.dom.element_data(n).is_some_and(is_text_control)) {
            if cmd && matches!(key, "z" | "Z" | "y" | "Y") {
                let undo = !shift && key.eq_ignore_ascii_case("z");
                self.run_edit(events, |cx| field_history(cx, node, undo, true));
                return true;
            }
            if matches!(key, "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown") && !meta {
                let h = &mut self.host;
                let value = control_value(&h.page.dom, node);
                let (a, f) = text_selection(h, node, &value);
                let next = match key {
                    "ArrowUp" | "ArrowDown" if h.page.dom.element_data(node).is_some_and(|e| e.is_html("textarea")) =>
                        editable::vertical(h, node, &value, f, key == "ArrowDown"),
                    "ArrowLeft" | "ArrowRight" if !shift && a != f =>
                        if key == "ArrowLeft" { a.min(f) } else { a.max(f) },
                    "ArrowLeft" | "ArrowRight" => editable::horizontal(h, node, &value, f, key == "ArrowRight", alt || ctrl),
                    _ => return false,
                };
                select_text(h, node, &value, if shift { a } else { next }, next);
                show_control(h, node);
                return true;
            }
            if matches!(key, "Backspace" | "Delete") && !meta && writable(&self.host, node) && self.js.is_some() {
                let forward = key == "Delete";
                self.run_edit(events, |cx| field_delete(cx, node, forward, alt || ctrl));
                return true;
            }
            return false;
        }
        let Some((host, mode)) = self.focused_host() else { return false };
        let (op, kind) = match key {
            "Backspace" | "Delete" => {
                let (forward, word) = (key == "Delete", alt || ctrl);
                (EditOp::Delete { forward, word }, match (forward, word) {
                    (false, false) => "deleteContentBackward", (true, false) => "deleteContentForward",
                    (false, true) => "deleteWordBackward", (true, true) => "deleteWordForward" })
            }
            "Enter" if shift || mode == EditableMode::PlaintextOnly => (EditOp::LineBreak, "insertLineBreak"),
            "Enter" => (EditOp::Paragraph, "insertParagraph"),
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End" => {
                self.run_edit(events, |cx| navigate(cx, host, key, shift, alt || ctrl));
                return true;
            }
            "a" | "A" if cmd => {
                self.run_edit(events, |cx| crate::editable_cmd::select_all(cx, Some(host)));
                return true;
            }
            "z" | "Z" if cmd => if shift { (EditOp::Redo, "historyRedo") } else { (EditOp::Undo, "historyUndo") },
            "y" | "Y" if cmd => (EditOp::Redo, "historyRedo"),
            "b" | "B" if cmd && mode == EditableMode::True => (EditOp::Format(1), "formatBold"),
            "i" | "I" if cmd && mode == EditableMode::True => (EditOp::Format(2), "formatItalic"),
            "u" | "U" if cmd && mode == EditableMode::True => (EditOp::Format(4), "formatUnderline"),
            _ => return !cmd && !matches!(key, "Tab" | "Escape"),
        };
        self.run_edit(events, |cx| user_edit(cx, host, op, &InputInit::new(kind, None)));
        true
    }

    /// Text typed with an editing host focused; whether editing took it.
    pub(crate) fn edit_text(&mut self, text: &str, events: &mut Events) -> bool {
        if self.composition_preedit().is_some() || self.picker_owns_input() { return true; }
        let Some((host, _)) = self.focused_host() else { return false };
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if !text.is_empty() {
            self.run_edit(events, |cx| user_edit(cx, host, EditOp::Text(&text), &InputInit::new("insertText", Some(&text))));
        }
        true
    }

    /// A press at `(x, y)` on `n`: the caret goes there when it is in an editing host; a double
    /// press selects the word, a triple one the block.
    pub(crate) fn edit_click(&mut self, n: NodeId, x: f32, y: f32, clicks: u8, events: &mut Events) {
        self.press_picker(n, events);
        self.press_drag(n, events);
        let Some((host, _)) = editing_host(&self.host, n) else { return };
        if self.host.input.focus != Some(host) && self.focused_host().is_none_or(|(f, _)| f != host) { return; }
        self.run_edit(events, |cx| {
            with_host(cx, |vm, h| {
                let p = caret_at(h, host, x, y).unwrap_or_else(|| Point::new(host, length(&h.page.dom, host)));
                let dom = &h.page.dom;
                let (a, f) = match clicks {
                    2 if is_text(dom, p.node) => {
                        let (s, e) = word_at(dom.character_data(p.node).unwrap_or_default(), p.offset);
                        (Point::new(p.node, s), Point::new(p.node, e))
                    }
                    3.. => { let b = block_of(dom, host, p.node); (Point::new(b, 0), Point::new(b, length(dom, b))) }
                    _ => (p, p),
                };
                select(vm, h, a, f);
                Ok(())
            })?;
            simple_event(cx, None, "selectionchange", "Event", None)
        });
    }

    /// The editing and clipboard inputs: copy, cut, paste and IME composition.
    pub(crate) fn edit_input(&mut self, input: WebInputEvent, events: &mut Events) {
        match input {
            WebInputEvent::Copy => self.clipboard_input("copy", None, events),
            WebInputEvent::Cut => self.clipboard_input("cut", None, events),
            WebInputEvent::Paste { text, html, png } => {
                let payload = makepad_web_types::ClipboardPayload { text, html, png };
                self.paste(payload, events);
            }
            WebInputEvent::CompositionStart => {
                self.host.sub.edit.st.composition = None;
                let field = self.host.input.focus.filter(|&n| writable(&self.host, n));
                let Some(host) = field.or_else(|| self.focused_host().map(|(n, _)| n)) else { return };
                let handle = self.host.page.dom.handle(host);
                self.run_edit(events, |cx| {
                    if !simple_event(cx, Some(host), "compositionstart", "CompositionEvent", Some(""))? { return Ok(false); }
                    let (vm, h) = host_parts(cx)?;
                    if h.page.dom.handle(host) != handle || !h.is_in_active_doc(host) { return Ok(false); }
                    let id = h.fresh_id();
                    if field.is_none() {
                        if editing_host(h, host).is_none() { return Ok(false); }
                        return editable::begin_composition(vm, h, host, id);
                    }
                    if !writable(h, host) { return Ok(false); }
                    let value = control_value(&h.page.dom, host);
                    let (a, f) = text_selection(h, host, &value);
                    h.sub.edit.st.composition = Some(CompositionState { id, host: handle.unwrap(), text_node: None,
                        start_utf16: a.min(f), len_utf16: a.abs_diff(f) });
                    Ok(true)
                });
            }
            WebInputEvent::CompositionUpdate { text } => self.compose_input(&text, false, events),
            WebInputEvent::CompositionEnd { text } => self.compose_input(&text, true, events),
            _ => {}
        }
    }

    /// The node and UTF-16 range to underline while the input method owns the caret.
    pub fn composition_preedit(&self) -> Option<(makepad_web_dom::NodeHandle, std::ops::Range<usize>)> {
        let c = self.host.sub.edit.st.composition?;
        let dom = &self.host.page.dom;
        let host = dom.resolve(c.host)?;
        if let Some(text) = c.text_node {
            if self.focused_host()?.0 != host || !dom.contains(host, dom.resolve(text)?) { return None; }
        } else if !writable(&self.host, host) { return None; }
        Some((c.text_node.unwrap_or(c.host), c.start_utf16..c.start_utf16 + c.len_utf16))
    }

    fn compose_input(&mut self, text: &str, commit: bool, events: &mut Events) {
        let Some(c) = self.host.sub.edit.st.composition else { return };
        if self.composition_preedit().is_none() {
            self.host.sub.edit.st.composition = None;
            return;
        }
        let host = c.host.id;
        self.run_edit(events, |cx| {
            if !commit { simple_event(cx, Some(host), "compositionupdate", "CompositionEvent", Some(text))?; }
            let changed = with_host(cx, |_, h| {
                let dom = &h.page.dom;
                if dom.resolve(c.host).is_none() { return Ok(false); }
                let field;
                let current = if let Some(n) = c.text_node {
                    let Some(s) = dom.resolve(n).and_then(|n| dom.character_data(n)) else { return Ok(false) };
                    s
                } else {
                    field = control_value(dom, host);
                    &field
                };
                let start = byte_at16(current, c.start_utf16);
                let end = byte_at16(current, c.start_utf16 + c.len_utf16);
                Ok(!commit || &current[start..end] != text)
            })?;
            if changed {
                let kind = if commit { "insertFromComposition" } else { "insertCompositionText" };
                let init = InputInit { composing: !commit, cancelable: false, ..InputInit::new(kind, Some(text)) };
                input_event(cx, host, &init)?;
                if c.text_node.is_some() {
                    let mode = with_host(cx, |_, h| Ok(h.page.dom.resolve(c.host).and_then(|n| editing_host(h, n))))?;
                    if let Some((n, mode)) = mode.filter(|(n, _)| *n == host) {
                        run_op(cx, n, mode, EditOp::Compose(text), Some(&init))?;
                    }
                } else if with_host(cx, |_, h| Ok(compose_control(h, c, text)))? {
                    input_event(cx, host, &InputInit { kind: "input", ..init })?;
                }
            }
            if commit {
                let live = with_host(cx, |_, h| {
                    h.sub.edit.st.composition = None;
                    Ok(h.page.dom.resolve(c.host).is_some())
                })?;
                if live { simple_event(cx, Some(host), "compositionend", "CompositionEvent", Some(text))?; }
            }
            Ok(())
        });
        if commit { self.host.sub.edit.st.composition = None; }
    }
}

fn writable(h: &WebHost, node: NodeId) -> bool {
    let dom = &h.page.dom;
    h.input.focus == Some(node) && dom.element_data(node).is_some_and(is_text_control)
        && !dom.has_attr(node, "readonly") && !crate::dom_adapter::is_disabled(dom, node) && h.is_in_active_doc(node)
}

fn compose_control(h: &mut WebHost, c: CompositionState, text: &str) -> bool {
    let Some(node) = h.page.dom.resolve(c.host).filter(|&n| writable(h, n)) else { return false };
    let mut value = control_value(&h.page.dom, node);
    let len = value.encode_utf16().count();
    let start = c.start_utf16.min(len);
    let end = (start + c.len_utf16).min(len);
    let textarea = h.page.dom.element_data(node).is_some_and(|e| e.is_html("textarea"));
    let mut room = h.page.dom.get_attr(node, "maxlength").and_then(|s| s.parse::<usize>().ok())
        .map_or(usize::MAX, |max| max.saturating_sub(len - (end - start)));
    let typed: String = text.chars().filter(|&ch| !ch.is_control() || (textarea && ch == '\n'))
        .take_while(|ch| if let Some(rest) = room.checked_sub(ch.len_utf16()) { room = rest; true } else { false }).collect();
    select_text(h, node, &value, start, end);
    replace_selection(h, node, &mut value, &typed);
    h.page.dom.form_state_mut(node).unwrap().value = Some(value);
    h.sub.edit.st.composition = Some(CompositionState { start_utf16: start, len_utf16: typed.encode_utf16().count(), ..c });
    show_control(h, node);
    true
}

/// Compute the deletion after beforeinput. A canceled operation must not even
/// extend the selection, and a listener may have changed the value or caret.
fn field_delete(cx: &mut JsContext, node: NodeId, forward: bool, word: bool) -> JsResult<bool> {
    let kind = match (forward, word) {
        (false, false) => "deleteContentBackward", (true, false) => "deleteContentForward",
        (false, true) => "deleteWordBackward", (true, true) => "deleteWordForward",
    };
    let init = InputInit::new(kind, None);
    let handle = with_host(cx, |_, h| Ok(h.page.dom.handle(node)))?;
    if !input_event(cx, node, &init)? { return Ok(false); }
    let changed = with_host(cx, |_, h| {
        if h.page.dom.handle(node) != handle || !writable(h, node) { return Ok(false); }
        let mut value = control_value(&h.page.dom, node);
        if !editable::delete_control(h, node, &mut value, forward, word) { return Ok(false); }
        h.page.dom.form_state_mut(node).unwrap().value = Some(value);
        show_control(h, node);
        if h.page.dom.element_data(node).is_some_and(|e| e.is_html("input")) {
            crate::cssom_runtime::show_typed_field(h, node);
        }
        Ok(true)
    })?;
    if changed { input_event(cx, node, &InputInit { kind: "input", cancelable: false, ..init })?; }
    Ok(changed)
}

fn field_history(cx: &mut JsContext, node: NodeId, undo: bool, user: bool) -> JsResult<bool> {
    let init = InputInit::new(if undo { "historyUndo" } else { "historyRedo" }, None);
    let handle = with_host(cx, |_, h| Ok(h.page.dom.handle(node).filter(|_| writable(h, node))))?;
    if handle.is_none() || (user && !input_event(cx, node, &init)?) { return Ok(false); }
    let changed = with_host(cx, |vm, h| Ok(h.page.dom.handle(node) == handle && writable(h, node) && editable::history(vm, h, node, undo)))?;
    if changed { input_event(cx, node, &InputInit { kind: "input", cancelable: false, ..init })?; }
    Ok(changed)
}

/// Moves the caret, or the selection's focus with `extend`, and fires `selectionchange`.
pub(crate) fn navigate(cx: &mut JsContext, host: NodeId, key: &str, extend: bool, word: bool) -> JsResult<bool> {
    with_host(cx, |vm, h| {
        let (a, f) = caret_in(vm, h, host);
        let dom = &h.page.dom;
        let (a, f) = if !extend && a != f && matches!(key, "ArrowLeft" | "ArrowRight") && !word {
            let (s, e) = ordered(dom, a, f);
            let p = if key == "ArrowLeft" { s } else { e };
            (p, p)
        } else {
            let to = moved(h, host, f, key, word);
            (if extend { a } else { to }, to)
        };
        select(vm, h, a, f);
        Ok(())
    })?;
    simple_event(cx, None, "selectionchange", "Event", None)
}
