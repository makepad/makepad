//! `OpaqueRange`: a live range over the value of a text control, in UTF-16 units. It names no
//! node, and it is cut off from the control once that leaves its tree or changes its type.
#![forbid(unsafe_code)]
use crate::js_host::{arg, method, host_parts, with_host, HostClass, WebHost};
use crate::cssom_view_js::line_rect;
use crate::text_runs::{self, TextRun};
use crate::tree_build::{control_value, dom_node, layout_id};
use makepad_js::vm::Vm;
use makepad_web_dom::{Dom, NodeId};
use makepad_web_layout::PaintContent;
use makepad_web_types::{FontSpec, FormControlKind, Point, Rect};

/// The space the painted face of a single-line field keeps left of its text.
const FIELD_PAD: f32 = 6.0;
/// The height of a line of text in a field, in ems.
const FIELD_LINE: f32 = 1.2;

#[derive(Clone, Copy)]
pub(crate) struct ValueRange {
    /// The control; `None` once disconnected.
    pub node: Option<NodeId>,
    pub start: usize,
    pub end: usize,
}

/// `removed` units at `offset` of the value of `node` became `added` ones: its ranges move as
/// those over a text node do when its data is replaced (DOM §4.10).
pub(crate) fn replaced(h: &mut WebHost, node: NodeId, offset: usize, removed: usize, added: usize) {
    let moved = |at: usize| {
        if at <= offset { at } else if at <= offset + removed { offset } else { at - removed + added }
    };
    for r in h.value_ranges.values_mut().filter(|r| r.node == Some(node)) {
        (r.start, r.end) = (moved(r.start), moved(r.end));
    }
}

/// `value` is about to take the place of the whole value of `node`.
pub(crate) fn assigned(h: &mut WebHost, node: NodeId, value: &str) {
    if h.value_ranges.is_empty() { return; }
    let old = control_value(&h.page.dom, node);
    if old != value { replaced(h, node, 0, old.encode_utf16().count(), value.encode_utf16().count()); }
}

fn disconnect(h: &mut WebHost, gone: impl Fn(&Dom, NodeId) -> bool) {
    let dom = &h.page.dom;
    for r in h.value_ranges.values_mut() {
        if r.node.is_some_and(|n| gone(dom, n)) { *r = ValueRange { node: None, start: 0, end: 0 }; }
    }
}

/// `removed` and the trees of its shadow hosts leave their tree.
pub(crate) fn removing(h: &mut WebHost, removed: NodeId) {
    if h.value_ranges.is_empty() { return; }
    disconnect(h, |dom, n| {
        let mut root = Some(n);
        while let Some(at) = root {
            if dom.contains(removed, at) { return true; }
            root = dom.shadow_host(dom.subtree_root(at));
        }
        false
    });
}

pub(crate) fn attr_changed(h: &mut WebHost, node: NodeId, key: &str) {
    if h.value_ranges.is_empty() { return; }
    match key {
        "type" => disconnect(h, |_, n| n == node),
        // The attribute is the value until something else sets that.
        "value" if h.page.dom.element_data(node).is_some_and(|e| e.form.as_ref().is_none_or(|f| f.value.is_none())) => {
            for r in h.value_ranges.values_mut().filter(|r| r.node == Some(node)) { (r.start, r.end) = (0, 0); }
        }
        _ => {}
    }
}

/// The offsets of `receiver`, when it is an `OpaqueRange`.
pub(crate) fn offsets(vm: &Vm, h: &WebHost, receiver: makepad_js::JsValue) -> Option<(usize, usize)> {
    let id = h.try_id(vm, receiver, HostClass::OpaqueRange)?;
    h.value_ranges.get(&id).map(|r| (r.start, r.end))
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    for name in ["HTMLInputElement", "HTMLTextAreaElement"] {
        method(vm, h.bootstrap_root_proto(name), "createValueRange", 2, |cx, t, a| {
            crate::dom_bindings::require_args(cx, a, 2)?;
            let start = cx.to_uint32(arg(a, 0))? as usize;
            let end = cx.to_uint32(arg(a, 1))? as usize;
            let (vm, h) = host_parts(cx)?;
            let n = h.node(vm, t, HostClass::Node)?;
            if !crate::html_controls::supports_text_selection(&h.page.dom, n) {
                return Err(h.dom_exception(vm, "NotSupportedError", "The control has no text to take a range of"));
            }
            let length = control_value(&h.page.dom, n).encode_utf16().count();
            if start > length || end > length {
                return Err(h.dom_exception(vm, "IndexSizeError", "Offset exceeds the value's length"));
            }
            let id = h.fresh_id();
            h.value_ranges.insert(id, ValueRange { node: Some(n), start, end: end.max(start) });
            Ok(h.alloc(vm, HostClass::OpaqueRange, id, vec![]))
        });
    }
    let proto = h.bootstrap_root_proto("OpaqueRange");
    method(vm, proto, "disconnect", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::OpaqueRange)?;
        h.value_ranges.insert(id, ValueRange { node: None, start: 0, end: 0 });
        Ok(makepad_js::JsValue::UNDEFINED)
    }));
    method(vm, proto, "getClientRects", 0, |cx, t, _| {
        let rects = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::OpaqueRange)?;
            let range = h.value_ranges[&id];
            Ok(if range.start == range.end { Vec::new() } else { client_rects(h, range) })
        })?;
        crate::cssom_view_js::rect_list(cx, rects)
    });
    method(vm, proto, "getBoundingClientRect", 0, |cx, t, _| {
        let rect = with_host(cx, |vm, h| {
            let id = h.receiver_id(vm, t, HostClass::OpaqueRange)?;
            let range = h.value_ranges[&id];
            Ok(crate::cssom_view_js::bounding_rect(&client_rects(h, range)))
        })?;
        crate::cssom_extra::geometry::dom_rect(cx, rect)
    });
}

/// The boxes of the text in `range`, one for each run on a line; for a collapsed range the
/// caret, of no width. None for a control without a box.
fn client_rects(h: &mut WebHost, range: ValueRange) -> Vec<Rect> {
    let Some(node) = range.node else { return Vec::new() };
    h.ensure_layout_for_js();
    let Some(index) = h.paint_tree.index_of(layout_id(node)) else { return Vec::new() };
    let value = control_value(&h.page.dom, node);
    let runs = match &h.paint_tree.nodes[index].content {
        PaintContent::Form(kind) => {
            let FormControlKind::TextInput { password, focused, caret, .. } = **kind else { return Vec::new() };
            vec![field_run(h, index, &value, password, focused.then_some(caret))]
        }
        _ => text_runs::of_text(&h.paint_tree, |id| dom_node(id, &h.owners) == Some(node), &value).unwrap_or_default(),
    };
    // A line without text has no run for the caret.
    let blank = range.start == range.end && !runs.iter().any(|r| r.start() <= range.start && range.start <= r.end());
    let parts = if blank { Vec::new() } else {
        text_runs::selection(&runs, range.start, range.end, &mut |font, texts| h.measure_widths(font, texts))
    };
    let mut out: Vec<Rect> = Vec::new();
    for (index, part) in parts {
        let part = line_rect(&h.paint_tree, index, part);
        // The caret splits the text it stands in, not its box.
        match out.last_mut().filter(|last| last.y == part.y && (last.right() - part.x).abs() < 0.5) {
            Some(last) => last.width = part.right() - last.x,
            None => out.push(part),
        }
    }
    if out.is_empty() { out.push(line_rect(&h.paint_tree, index, empty_line(h, index, &value, range.start, &runs))); }
    out
}

/// The caret on a line without text, below those before it.
fn empty_line(h: &WebHost, index: usize, value: &str, at: usize, runs: &[TextRun]) -> Rect {
    let content = h.paint_tree.nodes[index].content_box;
    let size = h.paint_tree.nodes[index].style.inherited.font_size;
    let breaks = |from: usize| value[crate::editable::byte_at16(value, from)..crate::editable::byte_at16(value, at)].matches('\n').count() as f32;
    match runs.iter().rfind(|r| r.end() <= at) {
        Some(run) => Rect::new(content.x, run.rect.y + run.rect.height * breaks(run.start()), 0.0, run.rect.height),
        None => Rect::new(content.x, content.y + size * FIELD_LINE * breaks(0), 0.0, size * FIELD_LINE),
    }
}

/// The text of a single-line field, which its face paints in one line centred in the box and
/// scrolled to show the caret.
fn field_run(h: &mut WebHost, index: usize, value: &str, password: bool, caret: Option<usize>) -> TextRun {
    let bullets = |units: fn(char) -> usize| -> String { value.chars().flat_map(|c| std::iter::repeat_n('\u{2022}', units(c))).collect() };
    // One bullet stands for a character; the run counts the units of the value.
    let (shown, text) = if password { (bullets(|_| 1), bullets(char::len_utf16)) } else { (value.to_owned(), value.to_owned()) };
    let node = &h.paint_tree.nodes[index];
    let (field, size) = (node.border_box, node.style.inherited.font_size);
    let font = FontSpec { size_px: size, ..FontSpec::default() };
    let before: String = shown.chars().take(caret.unwrap_or(0)).collect();
    let widths = h.measure_widths(&font, &[before, shown]);
    let height = (size * FIELD_LINE).min(field.height);
    let x = field.x + FIELD_PAD - if caret.is_some() { scroll_to(widths[0], field.width) } else { 0.0 };
    let rect = Rect::new(x, field.y + (field.height - height) * 0.5, widths[1], height);
    TextRun::plain(index, rect, font, text, 0)
}

/// How far a line of text scrolls in a field `room` long to show the caret at `caret`.
fn scroll_to(caret: f32, room: f32) -> f32 {
    (caret + 1.0 - (room - 2.0 * FIELD_PAD).max(0.0)).max(0.0)
}

/// The scroll position of the focused single-line field `node`, along its line of text.
pub(crate) fn field_scroll(h: &mut WebHost, node: NodeId) -> Option<Point> {
    if h.input.focus != Some(node) { return None; }
    let tree = h.holder_tree(node).unwrap_or(&h.paint_tree);
    let field = &tree.nodes[tree.index_of(layout_id(node))?];
    let PaintContent::Form(kind) = &field.content else { return None };
    let FormControlKind::TextInput { value, password, caret, .. } = &**kind else { return None };
    let before: String = value.chars().take(*caret).map(|c| if *password { '\u{2022}' } else { c }).collect();
    let font = FontSpec { size_px: field.style.inherited.font_size, ..FontSpec::default() };
    let (room, vertical) = (field.border_box, field.style.inherited.writing_mode().is_vertical());
    let width = h.measure_widths(&font, &[before])[0];
    Some(if vertical { Point::new(0.0, scroll_to(width, room.height)) } else { Point::new(scroll_to(width, room.width), 0.0) })
}
