#![forbid(unsafe_code)]
//! `window.find()`: selects the next occurrence of a text in what the document shows, as the
//! user's search would: rendered, visible and not inert. Cost: one walk over the rendered text
//! per call.

use crate::cssom_runtime::{scroll_node_into_view, ScrollAlign};
use crate::editable::{select, selected};
use crate::js_host::{arg, method, with_host, WebHost};
use crate::ranges::{compare, same_tree, Point};
use makepad_js::{error::JsResult, vm::Vm, JsContext, JsValue};
use makepad_web_css::{Display, Visibility, WhiteSpace};
use makepad_web_dom::{NodeData, NodeId};
use std::cmp::Ordering;

/// How the arguments of `find()` narrow the search.
struct Search {
    text: Vec<char>,
    case_sensitive: bool,
    backwards: bool,
    wrap: bool,
    whole_word: bool,
}

/// A character shown, and the text it stands in with its UTF-16 offsets there; none for the
/// break between two blocks.
#[derive(Clone, Copy)]
struct Shown {
    ch: char,
    at: Option<(NodeId, usize, usize)>,
}

fn collect(h: &WebHost, node: NodeId, out: &mut Vec<Shown>) {
    let dom = &h.page.dom;
    let Some(data) = dom.element_data(node) else { return };
    let Some(style) = h.holder_styles(node).and_then(|styles| styles.elements.get(&node)) else { return };
    let display = style.box_style.display;
    if display == Display::None { return; }
    let replaced = crate::tree_build::is_replaced(data) && !matches!(data.tag.as_str(), "button" | "svg");
    let breaks = replaced || !matches!(display, Display::Inline | Display::Contents);
    if breaks { out.push(Shown { ch: '\n', at: None }); }
    if replaced || style.box_style.skips_contents() { return; }
    let found = style.inherited.visibility == Visibility::Visible && !crate::focus_js::is_inert(h, node);
    let collapses = matches!(style.inherited.white_space, WhiteSpace::Normal | WhiteSpace::NoWrap);
    for kid in crate::tree_build::flat_kids(dom, node, data, &h.shadow) {
        let Some(NodeData::Text(text)) = dom.node(kid).map(|n| &n.data) else { collect(h, kid, out); continue };
        if !found { continue; }
        let mut offset = 0;
        for ch in text.chars() {
            let start = offset;
            offset += ch.len_utf16();
            let space = collapses && matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0C');
            if space && out.last().is_none_or(|c| matches!(c.ch, ' ' | '\n')) { continue; }
            out.push(Shown { ch: if space { ' ' } else { ch }, at: Some((kid, start, offset)) });
        }
    }
    if breaks { out.push(Shown { ch: '\n', at: None }); }
}

/// The first character of `shown` at `p` or after it.
fn index_of(h: &WebHost, shown: &[Shown], p: Point) -> usize {
    let dom = &h.page.dom;
    let inside = |c: &Shown| c.at.filter(|at| at.0 == p.node);
    let after = shown.iter().position(|c| inside(c).is_some_and(|(.., end)| end > p.offset))
        .or_else(|| shown.iter().rposition(|c| inside(c).is_some()).map(|i| i + 1));
    let mut last = None;
    after.or_else(|| shown.iter().position(|c| {
        // The place of a text decides for all of its characters.
        let Some((node, ..)) = c.at.filter(|at| last.replace(at.0) != Some(at.0)) else { return false };
        same_tree(dom, node, p.node) && compare(dom, Point::new(node, 0), p) == Ordering::Greater
    })).unwrap_or(shown.len())
}

impl Search {
    /// Where the text next is in what `doc` shows, from the selection on.
    fn next(&self, h: &WebHost, doc: NodeId) -> Option<(Point, Point)> {
        let mut shown = Vec::new();
        for root in h.page.dom.children(doc) { collect(h, root, &mut shown); }
        let fold = |c: char| if self.case_sensitive { c } else { c.to_lowercase().next().unwrap_or(c) };
        let text: Vec<char> = self.text.iter().copied().map(fold).collect();
        let folded: Vec<char> = shown.iter().map(|c| fold(c.ch)).collect();
        let in_word = |i: usize| folded.get(i).is_some_and(|c| c.is_alphanumeric());
        let matches = |&i: &usize| folded[i..].starts_with(&text)
            && !(self.whole_word && (i > 0 && in_word(i - 1) || in_word(i + text.len())));
        let last = (folded.len() + 1).checked_sub(text.len())?;
        let selection = selected(h).map(|(_, r)| r);
        let found = if self.backwards {
            let end = selection.map_or(folded.len(), |r| index_of(h, &shown, r.start));
            let from = (end + 1).saturating_sub(text.len()).min(last);
            (0..from).rev().find(matches).or_else(|| (from..last).rev().find(|i| self.wrap && matches(i)))
        } else {
            let from = selection.map_or(0, |r| index_of(h, &shown, r.end)).min(last);
            (from..last).find(matches).or_else(|| (0..from).find(|i| self.wrap && matches(i)))
        }?;
        let mut places = shown[found..found + text.len()].iter().filter_map(|c| c.at);
        let first = places.next()?;
        let (end, _, to) = places.last().unwrap_or(first);
        Some((Point::new(first.0, first.1), Point::new(end, to)))
    }
}

fn find(cx: &mut JsContext<'_>, t: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = arg(args, 0);
    let text = if text.is_undefined() { Vec::new() } else { cx.to_string(text)?.to_string().chars().collect() };
    let flag = |i: usize| cx.vm.truthy(arg(args, i));
    let search = Search { text, case_sensitive: flag(1), backwards: flag(2), wrap: flag(3), whole_word: flag(4) };
    let doc = with_host(cx, |vm, h| Ok(match crate::frames::window_receiver_frame(vm, h, t) {
        Some(frame) => h.frames.by_iframe.get(&frame).map(|f| f.doc),
        None => Some(h.page.doc),
    }))?;
    let Some(doc) = doc.filter(|_| !search.text.is_empty()) else { return Ok(JsValue::FALSE) };
    crate::ranges::within_selection(cx, doc, |cx| with_host(cx, |vm, h| {
        h.ensure_layout_for_js();
        let Some((start, end)) = search.next(h, doc) else { return Ok(JsValue::FALSE) };
        select(vm, h, start, end);
        if let Some(element) = h.page.dom.parent(start.node) {
            let (center, nearest) = (ScrollAlign::Center, ScrollAlign::Nearest);
            scroll_node_into_view(h, element, center, nearest, false, None, true);
        }
        Ok(JsValue::TRUE)
    }))
}

pub(crate) fn install(vm: &mut Vm) {
    method(vm, vm.global, "find", 0, find);
}
