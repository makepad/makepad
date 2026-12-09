#![forbid(unsafe_code)]
//! Live `contentEditable` editing: the editing host of a node (`contenteditable`, `designMode`),
//! the caret and selection on `WebHost::selected_range` with its direction, typing, deletion,
//! paragraph and line breaks, caret movement, IME composition and the per-host undo history.
//!
//! An edit runs inside the document's JS context: a cancelable `beforeinput` for the user's
//! edits (`preventDefault()` leaves the DOM alone and fires no `input`), the DOM change,
//! `selectionchange` and `input`. Offsets are UTF-16 code units, as in ranges.
//!
//! Cost per keystroke: typing changes one text node (O(its length)); a deletion or caret move
//! across nodes walks the host's leaves once (O(nodes in the host)); an undo snapshot serialises
//! the host (O(its markup)), once per typing run and once per other edit. Nothing runs per frame.
use crate::events_js::{dispatch, LiveEvent};
use crate::js_host::{field, with_host, HostClass, WebHost};
use crate::ranges::{compare, length, LiveRange, Point};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, PropFlags};
use makepad_web_dom::{Dom, Namespace, NodeId};
use makepad_web_layout::LineItem;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Duration;

/// Undo snapshots kept per editing host, and their markup bytes in all.
pub(crate) const MAX_UNDO: usize = 128;
const MAX_UNDO_BYTES: usize = 8 << 20;
/// Keystrokes closer together than this undo as one.
const TYPING_RUN_MS: f64 = 1000.0;
/// The elements an Enter splits and a deletion merges.
const BLOCKS: [&str; 11] = ["p", "div", "li", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "pre"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EditableMode { True, PlaintextOnly }

#[derive(Clone, Debug)]
pub(crate) struct UndoSnapshot {
    pub html: String,
    pub anchor_path: (Vec<usize>, usize),
    pub focus_path: (Vec<usize>, usize),
    pub timestamp_ms: f64,
    pub coalescable_typing: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CompositionState {
    pub host: NodeId,
    pub text_node: NodeId,
    pub start_utf16: usize,
    pub len_utf16: usize,
}

pub(crate) struct EditableHostState {
    pub anchor_is_end: bool,
    pub pending_marks: u8, // bitmask: BOLD=1, ITALIC=2, UNDERLINE=4, STRIKE=8
    pub composition: Option<CompositionState>,
    pub undo_stacks: HashMap<NodeId, Vec<UndoSnapshot>>, // capped at 128 per host
    pub redo_stacks: HashMap<NodeId, Vec<UndoSnapshot>>,
    pub last_user_activation_ms: f64,
}

impl Default for EditableHostState {
    fn default() -> Self {
        Self { anchor_is_end: false, pending_marks: 0, composition: None, undo_stacks: HashMap::new(),
            redo_stacks: HashMap::new(), last_user_activation_ms: f64::NEG_INFINITY }
    }
}

/// Lane E's per-document state: editing, and the Clipboard API beside it.
#[derive(Default)]
pub(crate) struct EditSubsystem {
    pub st: EditableHostState,
    pub clip: crate::clipboard_js::ClipboardState,
    pub design_mode: bool,
    /// The selection range `st.anchor_is_end` speaks of; another range is forward.
    pub dir_range: u64,
    /// The private key under which an `InputEvent` keeps its target ranges.
    pub ranges_key: Option<Atom>,
}

impl EditSubsystem {
    pub(crate) fn owns_class(&self, class: HostClassId) -> bool { self.clip.owns_class(class) }
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        if let Some(key) = self.ranges_key { tr.mark_atom(key); }
        self.clip.mark_roots(tr);
    }
    pub(crate) fn trace_object(&mut self, _class: HostClassId, _id: u64, _tr: &mut GcTracer<'_>) {}
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) { self.clip.finalize_object(class, id); }
    pub(crate) fn shutdown(&mut self) {
        self.st.composition = None;
        self.clip.shutdown();
    }
    pub(crate) fn has_pending_work(&self) -> bool { self.clip.has_pending_reads() }
    pub(crate) fn next_wakeup(&self) -> Option<Duration> { None }
}

/// What an edit does.
#[derive(Clone, Copy)]
pub(crate) enum EditOp<'a> {
    Text(&'a str),
    /// Sanitised markup (rich hosts only).
    Html(&'a str),
    Paragraph,
    LineBreak,
    Delete { forward: bool, word: bool },
    DeleteSelection,
    /// Replaces the composition's text.
    Compose(&'a str),
    Format(u8),
    Undo,
    Redo,
}

// ----- editing hosts -----

fn explicit(dom: &Dom, n: NodeId) -> Option<Option<EditableMode>> {
    let v = dom.element_data(n)?.attr("contenteditable")?;
    Some(match v.to_ascii_lowercase().as_str() {
        "" | "true" => Some(EditableMode::True),
        "plaintext-only" => Some(EditableMode::PlaintextOnly),
        "false" => None,
        _ => return None,
    })
}

/// The nearest valid contenteditable declaration determines inherited editability.
pub(crate) fn is_editable(dom: &Dom, n: NodeId) -> bool {
    std::iter::once(n).chain(dom.ancestors(n)).find_map(|node| explicit(dom, node)).flatten().is_some()
}

pub(crate) fn invalidate_focus_text_overflow(h: &mut WebHost, node: NodeId) {
    if h.styles.elements.get(&node).is_some_and(|s| s.box_style.text_overflow != makepad_web_css::TextOverflow::Clip)
        && is_editable(&h.page.dom, node) {
        h.dirty.layout = true;
    }
}

pub(crate) fn document_element(dom: &Dom, doc: NodeId) -> Option<NodeId> {
    dom.children(doc).find(|&c| dom.element_data(c).is_some())
}

/// The outermost editable element around `n` (itself included), and its mode.
pub(crate) fn editing_host(h: &WebHost, n: NodeId) -> Option<(NodeId, EditableMode)> {
    let dom = &h.page.dom;
    let mut host = None;
    let mut cur = Some(n);
    while let Some(c) = cur {
        match explicit(dom, c) {
            Some(Some(mode)) => host = Some((c, mode)),
            Some(None) => return host,
            None => {}
        }
        cur = dom.parent(c);
    }
    if h.sub.edit.design_mode && dom.contains(h.page.doc, n) {
        return document_element(dom, h.page.doc).map(|e| (e, EditableMode::True));
    }
    host
}

fn is_block(dom: &Dom, n: NodeId) -> bool {
    dom.element_data(n).is_some_and(|e| e.ns == Namespace::Html && BLOCKS.contains(&e.tag.as_str()))
}

/// The nearest block around `n` inside the host, else the host.
pub(crate) fn block_of(dom: &Dom, host: NodeId, n: NodeId) -> NodeId {
    let mut cur = n;
    while cur != host {
        if is_block(dom, cur) { return cur; }
        match dom.parent(cur) { Some(p) => cur = p, None => return host }
    }
    host
}

/// The child of `top` that holds `n`.
fn child_of(dom: &Dom, top: NodeId, n: NodeId) -> Option<NodeId> {
    let mut cur = n;
    loop {
        let p = dom.parent(cur)?;
        if p == top { return Some(cur); }
        cur = p;
    }
}

pub(crate) fn index(dom: &Dom, n: NodeId) -> usize {
    std::iter::successors(dom.prev_sibling(n), |&s| dom.prev_sibling(s)).count()
}

pub(crate) fn is_text(dom: &Dom, n: NodeId) -> bool { dom.node(n).is_some_and(|x| x.is_text()) }
fn is_tag(dom: &Dom, n: NodeId, tag: &str) -> bool { dom.element_data(n).is_some_and(|e| e.is_html(tag)) }
fn is_leaf(dom: &Dom, n: NodeId) -> bool {
    is_text(dom, n) || ["br", "img", "hr"].iter().any(|t| is_tag(dom, n, t))
}

/// The host's text nodes and atoms (`br`, `img`, `hr`), in tree order.
fn leaves(dom: &Dom, host: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut n = dom.first_child(host);
    while let Some(c) = n {
        if is_leaf(dom, c) {
            out.push(c);
            n = skip(dom, host, c);
        } else {
            n = dom.next_in_tree_order(host, c);
        }
    }
    out
}
pub(crate) fn skip(dom: &Dom, root: NodeId, n: NodeId) -> Option<NodeId> {
    let mut cur = n;
    loop {
        if cur == root { return None; }
        if let Some(s) = dom.next_sibling(cur) { return Some(s); }
        cur = dom.parent(cur)?;
    }
}
pub(crate) fn start_of(dom: &Dom, n: NodeId) -> Point {
    if is_text(dom, n) { Point::new(n, 0) } else { Point::new(dom.parent(n).unwrap_or(n), index(dom, n)) }
}
pub(crate) fn end_of(dom: &Dom, n: NodeId) -> Point {
    if is_text(dom, n) { Point::new(n, length(dom, n)) } else { Point::new(dom.parent(n).unwrap_or(n), index(dom, n) + 1) }
}
fn prev_leaf(dom: &Dom, host: NodeId, p: Point) -> Option<NodeId> {
    leaves(dom, host).into_iter().rev().find(|&l| l != p.node && compare(dom, end_of(dom, l), p) != Ordering::Greater)
}
fn next_leaf(dom: &Dom, host: NodeId, p: Point) -> Option<NodeId> {
    leaves(dom, host).into_iter().find(|&l| l != p.node && compare(dom, start_of(dom, l), p) != Ordering::Less)
}

/// `p` moved into the text beside it when it sits between nodes.
pub(crate) fn text_point(dom: &Dom, p: Point) -> Point {
    if is_text(dom, p.node) || dom.element_data(p.node).is_none() { return p; }
    let deepest = |mut n: NodeId, first: bool| {
        while !is_leaf(dom, n) {
            match if first { dom.first_child(n) } else { dom.last_child(n) } { Some(c) => n = c, None => break }
        }
        n
    };
    if let Some(c) = dom.children(p.node).nth(p.offset) {
        let l = deepest(c, true);
        if is_text(dom, l) { return Point::new(l, 0); }
    }
    if p.offset > 0 {
        if let Some(c) = dom.children(p.node).nth(p.offset - 1) {
            let l = deepest(c, false);
            if is_text(dom, l) { return Point::new(l, length(dom, l)); }
        }
    }
    p
}

// ----- text in UTF-16 units -----

pub(crate) fn byte_at16(s: &str, at: usize) -> usize {
    let mut u = 0;
    for (b, c) in s.char_indices() {
        if u >= at { return b; }
        u += c.len_utf16();
    }
    s.len()
}
fn is_word(c: char) -> bool { c.is_alphanumeric() || c == '_' }
/// The units a character or a word step moves from `off`.
fn step(s: &str, off: usize, forward: bool, word: bool) -> usize {
    let at = byte_at16(s, off);
    let chars: Vec<char> = if forward { s[at..].chars().collect() } else { s[..at].chars().rev().collect() };
    if !word { return chars.first().map_or(0, |c| c.len_utf16()); }
    let gap = chars.iter().take_while(|c| !is_word(**c)).count();
    let run = chars[gap..].iter().take_while(|c| is_word(**c)).count();
    chars[..gap + run].iter().map(|c| c.len_utf16()).sum()
}

/// The word around `off` in `s`, as UTF-16 offsets.
pub(crate) fn word_at(s: &str, off: usize) -> (usize, usize) {
    let at = byte_at16(s, off);
    let back: usize = s[..at].chars().rev().take_while(|c| is_word(*c)).map(char::len_utf16).sum();
    let fwd: usize = s[at..].chars().take_while(|c| is_word(*c)).map(char::len_utf16).sum();
    (off - back, off + fwd)
}

// ----- DOM primitives -----

pub(crate) fn splice(h: &mut WebHost, n: NodeId, at: usize, remove: usize, insert: &str) {
    let Some(old) = h.page.dom.character_data(n) else { return };
    let (a, b) = (byte_at16(old, at), byte_at16(old, at + remove));
    let data = format!("{}{insert}{}", &old[..a], &old[b..]);
    crate::ranges::data_changed(h, n, at, remove, insert.encode_utf16().count());
    h.page.dom.set_character_data(n, &data);
}
pub(crate) fn put(h: &mut WebHost, parent: NodeId, child: NodeId, before: Option<NodeId>) {
    if h.page.dom.parent(child).is_some() { crate::ranges::removing(h, child); }
    if h.page.dom.insert_before(parent, child, before).is_ok() { crate::ranges::inserted(h, parent, child, 1); }
}
pub(crate) fn take(h: &mut WebHost, n: NodeId) { crate::dom_replace::detach(h, n); }
pub(crate) fn new_text(vm: &mut Vm, h: &mut WebHost, s: &str) -> JsResult<NodeId> {
    crate::dom_bindings::reserve(vm, h, 1)?;
    Ok(h.page.dom.create_text(s))
}
pub(crate) fn new_elem(vm: &mut Vm, h: &mut WebHost, tag: &str) -> JsResult<NodeId> {
    crate::dom_bindings::reserve(vm, h, 1)?;
    Ok(h.page.dom.create_element(Namespace::Html, tag))
}
fn shallow(vm: &mut Vm, h: &mut WebHost, n: NodeId) -> JsResult<NodeId> {
    let (tag, attrs) = h.page.dom.element_data(n).map(|e| (e.tag.clone(),
        e.attrs.iter().filter(|a| a.name != "id").map(|a| (a.name.clone(), a.value.clone())).collect::<Vec<_>>()))
        .unwrap_or_else(|| ("div".into(), Vec::new()));
    let el = new_elem(vm, h, &tag)?;
    for (k, v) in attrs { h.page.dom.set_attr(el, &k, &v); }
    Ok(el)
}

/// Splits text `t` at `at`; the tail is a new text node after it. Range points move with it.
fn split_text(vm: &mut Vm, h: &mut WebHost, t: NodeId, at: usize) -> JsResult<NodeId> {
    let data = h.page.dom.character_data(t).unwrap_or_default().to_owned();
    let tail = new_text(vm, h, &data[byte_at16(&data, at)..])?;
    let (parent, next) = (h.page.dom.parent(t), h.page.dom.next_sibling(t));
    if let Some(parent) = parent { put(h, parent, tail, next); }
    for r in h.ranges.values_mut() {
        for p in [&mut r.start, &mut r.end] {
            if p.node == t && p.offset > at { *p = Point::new(tail, p.offset - at); }
        }
    }
    splice(h, t, at, length(&h.page.dom, t) - at, "");
    Ok(tail)
}

/// `p` as a place between children, splitting its text node.
pub(crate) fn boundary(vm: &mut Vm, h: &mut WebHost, p: Point) -> JsResult<(NodeId, usize)> {
    let dom = &h.page.dom;
    if !is_text(dom, p.node) { return Ok((p.node, p.offset)); }
    let Some(parent) = dom.parent(p.node) else { return Ok((p.node, p.offset)) };
    let i = index(dom, p.node);
    if p.offset == 0 { return Ok((parent, i)); }
    if p.offset < length(dom, p.node) { split_text(vm, h, p.node, p.offset)?; }
    Ok((parent, i + 1))
}

/// Splits the ancestors from `parent` up to `top` at child `idx`; the right half of `top` is
/// returned, placed after it.
pub(crate) fn split_at(vm: &mut Vm, h: &mut WebHost, top: NodeId, mut parent: NodeId, mut idx: usize) -> JsResult<NodeId> {
    let mut carry = None;
    loop {
        let clone = shallow(vm, h, parent)?;
        if let Some(c) = carry { put(h, clone, c, None); }
        let tail: Vec<NodeId> = h.page.dom.children(parent).skip(idx).collect();
        for n in tail { put(h, clone, n, None); }
        let up = h.page.dom.parent(parent);
        if parent == top || up.is_none() {
            let next = h.page.dom.next_sibling(parent);
            if let Some(up) = up { put(h, up, clone, next); }
            return Ok(clone);
        }
        idx = index(&h.page.dom, parent) + 1;
        carry = Some(clone);
        parent = up.unwrap();
    }
}

fn has_content(dom: &Dom, n: NodeId) -> bool {
    dom.descendants(n).any(|d| dom.character_data(d).is_some_and(|s| !s.is_empty()) && is_text(dom, d)
        || ["br", "img", "hr"].iter().any(|t| is_tag(dom, d, t)))
}
/// Gives an empty block a `<br>` so its line keeps its height.
pub(crate) fn placeholder(vm: &mut Vm, h: &mut WebHost, block: NodeId) -> JsResult<()> {
    if has_content(&h.page.dom, block) { return Ok(()); }
    let br = new_elem(vm, h, "br")?;
    put(h, block, br, None);
    Ok(())
}

// ----- selection -----

pub(crate) fn selected(h: &WebHost) -> Option<(u64, LiveRange)> {
    h.selected_range.and_then(|(id, _)| h.ranges.get(&id).map(|r| (id, *r)))
}
/// The selection's anchor and focus, in the direction it was made.
pub(crate) fn anchor_focus(h: &WebHost) -> Option<(Point, Point)> {
    let (id, r) = selected(h)?;
    Some(if h.sub.edit.st.anchor_is_end && h.sub.edit.dir_range == id { (r.end, r.start) } else { (r.start, r.end) })
}
/// Selects from `anchor` to `focus`, keeping the direction.
pub(crate) fn select(vm: &mut Vm, h: &mut WebHost, anchor: Point, focus: Point) {
    let backward = compare(&h.page.dom, anchor, focus) == Ordering::Greater;
    let r = if backward { LiveRange { start: focus, end: anchor } } else { LiveRange { start: anchor, end: focus } };
    let id = match h.selected_range {
        Some((id, _)) if h.ranges.contains_key(&id) => { h.ranges.insert(id, r); id }
        _ => {
            let id = h.fresh_id();
            h.ranges.insert(id, r);
            let obj = h.alloc(vm, HostClass::Range, id, vec![]).as_obj().unwrap();
            h.selected_range = Some((id, obj));
            id
        }
    };
    h.sub.edit.st.anchor_is_end = backward;
    h.sub.edit.dir_range = id;
}
/// The selection when it is inside `host`; else a caret at the host's start.
pub(crate) fn caret_in(vm: &mut Vm, h: &mut WebHost, host: NodeId) -> (Point, Point) {
    if let Some((a, f)) = anchor_focus(h).filter(|(a, f)| h.page.dom.contains(host, a.node) && h.page.dom.contains(host, f.node)) {
        return (a, f);
    }
    let p = Point::new(host, 0);
    select(vm, h, p, p);
    (p, p)
}
pub(crate) fn ordered(dom: &Dom, a: Point, b: Point) -> (Point, Point) {
    if compare(dom, a, b) == Ordering::Greater { (b, a) } else { (a, b) }
}

// ----- edits -----

/// Removes what lies between `a` and `b`, merging the blocks they were in. Returns the caret.
pub(crate) fn delete_range(h: &mut WebHost, host: NodeId, a: Point, b: Point) -> JsResult<Point> {
    let (s, e) = ordered(&h.page.dom, a, b);
    if s == e { return Ok(s); }
    if s.node == e.node && is_text(&h.page.dom, s.node) {
        splice(h, s.node, s.offset, e.offset - s.offset, "");
        return Ok(s);
    }
    let dom = &h.page.dom;
    let (sb, eb) = (block_of(dom, host, s.node), block_of(dom, host, e.node));
    let mut doomed = Vec::new();
    let mut n = dom.first_child(host);
    while let Some(c) = n {
        if compare(dom, start_of(dom, c), s) != Ordering::Less && compare(dom, end_of(dom, c), e) != Ordering::Greater
            && !(c == s.node || c == e.node) {
            doomed.push(c);
            n = skip(dom, host, c);
        } else {
            n = dom.next_in_tree_order(host, c);
        }
    }
    let e_text = is_text(dom, e.node).then_some(e);
    if is_text(dom, s.node) { splice(h, s.node, s.offset, length(&h.page.dom, s.node) - s.offset, ""); }
    if let Some(e) = e_text { splice(h, e.node, 0, e.offset, ""); }
    for d in doomed { if h.page.dom.parent(d).is_some() { take(h, d); } }
    if sb != eb && h.page.dom.contains(host, eb) && !h.page.dom.contains(eb, sb) {
        merge(h, host, s, eb);
    }
    Ok(s)
}

/// Moves the line of block `src` (its children, or the inline run in the host) to just after
/// `at`, and drops `src` when it is left empty.
fn merge(h: &mut WebHost, host: NodeId, at: Point, src_node: NodeId) {
    let dom = &h.page.dom;
    let db = block_of(dom, host, at.node);
    let sb = block_of(dom, host, src_node);
    let moved: Vec<NodeId> = if sb != host && !dom.contains(sb, db) {
        dom.children(sb).collect()
    } else {
        let Some(first) = child_of(dom, sb, src_node).or(Some(src_node)).filter(|&n| dom.parent(n) == Some(sb)) else { return };
        std::iter::successors(Some(first), |&n| dom.next_sibling(n)).take_while(|&n| !is_block(dom, n)).collect()
    };
    let after = if at.node == db { dom.children(db).nth(at.offset.saturating_sub(1)).filter(|_| at.offset > 0) }
        else { child_of(dom, db, at.node) };
    let before = match after { Some(a) => dom.next_sibling(a), None => dom.first_child(db) };
    let only_br = dom.children(db).count() == 1 && dom.first_child(db).is_some_and(|c| is_tag(dom, c, "br"));
    if only_br && !moved.is_empty() { let br = dom.first_child(db).unwrap(); take(h, br); }
    let before = before.filter(|&b| h.page.dom.parent(b) == Some(db));
    for n in moved {
        if is_tag(&h.page.dom, n, "br") && h.page.dom.next_sibling(n).is_none() && has_content(&h.page.dom, db) { take(h, n); continue; }
        put(h, db, n, before);
    }
    if sb != host && !h.page.dom.contains(sb, db) && h.page.dom.first_child(sb).is_none() { take(h, sb); }
}

fn insert_text(vm: &mut Vm, h: &mut WebHost, host: NodeId, mode: EditableMode, p: Point, text: &str) -> JsResult<Point> {
    let p = text_point(&h.page.dom, p);
    let marks = std::mem::take(&mut h.sub.edit.st.pending_marks);
    if marks != 0 && mode == EditableMode::True {
        return crate::editable_cmd::insert_marked(vm, h, host, p, text, marks);
    }
    let dom = &h.page.dom;
    if is_text(dom, p.node) {
        splice(h, p.node, p.offset, 0, text);
        return Ok(Point::new(p.node, p.offset + text.encode_utf16().count()));
    }
    let mut at = p.offset;
    if dom.children(p.node).count() == 1 && dom.first_child(p.node).is_some_and(|c| is_tag(dom, c, "br")) {
        take(h, h.page.dom.first_child(p.node).unwrap());
        at = 0;
    }
    let t = new_text(vm, h, text)?;
    let mut before = h.page.dom.children(p.node).nth(at);
    // A line break's trailing placeholder goes once its line has text.
    let dom = &h.page.dom;
    if let Some(b) = before.filter(|&b| is_tag(dom, b, "br") && dom.next_sibling(b).is_none() && dom.prev_sibling(b).is_some_and(|s| is_tag(dom, s, "br"))) {
        take(h, b);
        before = None;
    }
    put(h, p.node, t, before);
    Ok(Point::new(t, length(&h.page.dom, t)))
}

/// Inserts `node` (a fragment's children when it is one) at `p`; the caret after it.
pub(crate) fn insert_nodes(vm: &mut Vm, h: &mut WebHost, p: Point, node: NodeId) -> JsResult<Point> {
    let (parent, idx) = boundary(vm, h, text_point(&h.page.dom, p))?;
    let dom = &h.page.dom;
    if dom.children(parent).count() == 1 && dom.first_child(parent).is_some_and(|c| is_tag(dom, c, "br")) {
        take(h, h.page.dom.first_child(parent).unwrap());
    }
    let before = h.page.dom.children(parent).nth(idx);
    let kids: Vec<NodeId> = if h.page.dom.node(node).is_some_and(|n| n.is_fragment()) { h.page.dom.children(node).collect() } else { vec![node] };
    for &k in &kids { put(h, parent, k, before); }
    Ok(kids.last().map_or(Point::new(parent, idx), |&l| {
        let dom = &h.page.dom;
        let deepest = std::iter::successors(Some(l), |&n| dom.last_child(n)).last().unwrap_or(l);
        if is_text(dom, deepest) { Point::new(deepest, length(dom, deepest)) } else { end_of(dom, l) }
    }))
}

fn paragraph(vm: &mut Vm, h: &mut WebHost, host: NodeId, p: Point) -> JsResult<Point> {
    let block = block_of(&h.page.dom, host, p.node);
    let (parent, idx) = boundary(vm, h, p)?;
    let new_block = if block != host {
        split_at(vm, h, block, parent, idx)?
    } else {
        let mut idx = idx;
        if parent != host {
            let top = child_of(&h.page.dom, host, parent).unwrap_or(parent);
            let right = split_at(vm, h, top, parent, idx)?;
            idx = index(&h.page.dom, right);
        }
        let div = new_elem(vm, h, "div")?;
        let run: Vec<NodeId> = h.page.dom.children(host).skip(idx).take_while(|&n| !is_block(&h.page.dom, n)).collect();
        let before = h.page.dom.children(host).nth(idx);
        put(h, host, div, before);
        for n in run { put(h, div, n, None); }
        if h.page.dom.prev_sibling(div).is_none_or(|s| is_block(&h.page.dom, s)) {
            let empty = new_elem(vm, h, "div")?;
            put(h, host, empty, Some(div));
            placeholder(vm, h, empty)?;
        }
        div
    };
    if block != host { placeholder(vm, h, block)?; }
    placeholder(vm, h, new_block)?;
    Ok(text_point(&h.page.dom, Point::new(new_block, 0)))
}

fn line_break(vm: &mut Vm, h: &mut WebHost, host: NodeId, p: Point) -> JsResult<Point> {
    let (parent, idx) = boundary(vm, h, p)?;
    let br = new_elem(vm, h, "br")?;
    let before = h.page.dom.children(parent).nth(idx);
    put(h, parent, br, before);
    let after = end_of(&h.page.dom, br);
    let block = block_of(&h.page.dom, host, br);
    if leaves(&h.page.dom, block).last() == Some(&br) {
        let tail = new_elem(vm, h, "br")?;
        put(h, parent, tail, h.page.dom.next_sibling(br));
    }
    Ok(after)
}

fn delete(h: &mut WebHost, host: NodeId, p: Point, forward: bool, word: bool) -> JsResult<Option<Point>> {
    let dom = &h.page.dom;
    let p = text_point(dom, p);
    if let Some(s) = dom.character_data(p.node).filter(|_| is_text(dom, p.node)) {
        let units = step(s, p.offset, forward, word);
        if units > 0 {
            let at = if forward { p.offset } else { p.offset - units };
            splice(h, p.node, at, units, "");
            return Ok(Some(Point::new(p.node, at)));
        }
    }
    let Some(leaf) = (if forward { next_leaf(dom, host, p) } else { prev_leaf(dom, host, p) }) else { return Ok(None) };
    let same = block_of(dom, host, leaf) == block_of(dom, host, p.node);
    if !is_text(dom, leaf) {
        let lb = block_of(dom, host, leaf);
        let lone = !same && lb != host && leaves(dom, lb) == [leaf];
        let at = start_of(dom, if lone { lb } else { leaf });
        take(h, if lone { lb } else { leaf });
        return Ok(Some(if lone { p } else { at }));
    }
    if same {
        let s = dom.character_data(leaf).unwrap_or_default();
        let at = if forward { 0 } else { length(dom, leaf) };
        let units = step(s, at, forward, word);
        let at = if forward { 0 } else { at - units };
        splice(h, leaf, at, units, "");
        return Ok(Some(if forward { p } else { Point::new(leaf, at) }));
    }
    let (at, src) = if forward { (p, leaf) } else { (end_of(dom, leaf), p.node) };
    merge(h, host, at, src);
    Ok(Some(if forward { p } else { at }))
}

/// Applies `op` in `host`; whether the DOM changed. The selection ends where the edit did.
pub(crate) fn apply(vm: &mut Vm, h: &mut WebHost, host: NodeId, mode: EditableMode, op: EditOp<'_>) -> JsResult<bool> {
    match op {
        EditOp::Undo => return crate::editable_cmd::history(vm, h, host, true),
        EditOp::Redo => return crate::editable_cmd::history(vm, h, host, false),
        EditOp::Format(bit) => return crate::editable_cmd::format(vm, h, host, bit),
        _ => {}
    }
    let (a, f) = caret_in(vm, h, host);
    let now = h.clock.now();
    let typing = matches!(op, EditOp::Text(_));
    let stack = h.sub.edit.st.undo_stacks.entry(host).or_default();
    let continues = typing && stack.last().is_some_and(|s| s.coalescable_typing && now - s.timestamp_ms < TYPING_RUN_MS);
    if let Some(last) = stack.last_mut().filter(|_| continues) { last.timestamp_ms = now; }
    let before = (!continues && !matches!(op, EditOp::Compose(_))).then(|| snapshot(h, host, typing));
    let generation = h.page.dom.generation();
    let caret = match op {
        EditOp::Compose(text) => return compose(vm, h, text),
        EditOp::Text(t) => { let p = delete_range(h, host, a, f)?; Some(insert_text(vm, h, host, mode, p, t)?) }
        EditOp::Html(markup) if mode == EditableMode::True => {
            let p = delete_range(h, host, a, f)?;
            let frag = crate::editable_cmd::sanitized_fragment(vm, h, host, markup)?;
            let caret = insert_nodes(vm, h, p, frag)?;
            h.page.dom.free_subtree(frag);
            Some(caret)
        }
        EditOp::Html(markup) => {
            let p = delete_range(h, host, a, f)?;
            let text = crate::editable_cmd::markup_text(vm, h, host, markup)?;
            Some(insert_text(vm, h, host, mode, p, &text)?)
        }
        EditOp::Paragraph | EditOp::LineBreak if mode == EditableMode::PlaintextOnly => {
            let p = delete_range(h, host, a, f)?; Some(insert_text(vm, h, host, mode, p, "\n")?)
        }
        EditOp::Paragraph => { let p = delete_range(h, host, a, f)?; Some(paragraph(vm, h, host, p)?) }
        EditOp::LineBreak => { let p = delete_range(h, host, a, f)?; Some(line_break(vm, h, host, p)?) }
        EditOp::Delete { .. } | EditOp::DeleteSelection if a != f => Some(delete_range(h, host, a, f)?),
        EditOp::Delete { forward, word } => delete(h, host, a, forward, word)?,
        _ => None,
    };
    let Some(caret) = caret else { return Ok(false) };
    select(vm, h, caret, caret);
    if h.page.dom.generation() == generation { return Ok(false); }
    if let Some(snap) = before { push_undo(h, host, snap); }
    h.sub.edit.st.redo_stacks.remove(&host);
    h.dirty.layout = true;
    Ok(true)
}

fn compose(vm: &mut Vm, h: &mut WebHost, text: &str) -> JsResult<bool> {
    let Some(c) = h.sub.edit.st.composition.clone() else { return Ok(false) };
    if !h.page.dom.contains(c.host, c.text_node) { h.sub.edit.st.composition = None; return Ok(false); }
    let start = c.start_utf16.min(length(&h.page.dom, c.text_node));
    let len = c.len_utf16.min(length(&h.page.dom, c.text_node) - start);
    splice(h, c.text_node, start, len, text);
    let len = text.encode_utf16().count();
    if let Some(state) = &mut h.sub.edit.st.composition { state.start_utf16 = start; state.len_utf16 = len; }
    let p = Point::new(c.text_node, start + len);
    select(vm, h, p, p);
    h.dirty.layout = true;
    Ok(true)
}

// ----- undo snapshots -----

fn path(dom: &Dom, host: NodeId, p: Point) -> (Vec<usize>, usize) {
    let mut out = Vec::new();
    let mut n = p.node;
    while n != host {
        let Some(parent) = dom.parent(n) else { return (Vec::new(), 0) };
        out.push(index(dom, n));
        n = parent;
    }
    out.reverse();
    (out, p.offset)
}
pub(crate) fn resolve(dom: &Dom, host: NodeId, (steps, offset): &(Vec<usize>, usize)) -> Point {
    let mut n = host;
    for &i in steps {
        match dom.children(n).nth(i) { Some(c) => n = c, None => break }
    }
    Point::new(n, (*offset).min(length(dom, n)))
}
pub(crate) fn snapshot(h: &WebHost, host: NodeId, typing: bool) -> UndoSnapshot {
    let dom = &h.page.dom;
    let (a, f) = anchor_focus(h).filter(|(a, f)| dom.contains(host, a.node) && dom.contains(host, f.node))
        .unwrap_or((Point::new(host, 0), Point::new(host, 0)));
    UndoSnapshot { html: dom.serialize_children(host), anchor_path: path(dom, host, a), focus_path: path(dom, host, f),
        timestamp_ms: h.clock.now(), coalescable_typing: typing }
}
/// Pushes onto the host's undo stack, dropping the oldest past 128 entries or 8 MiB.
pub(crate) fn push_undo(h: &mut WebHost, host: NodeId, snap: UndoSnapshot) {
    let stack = h.sub.edit.st.undo_stacks.entry(host).or_default();
    stack.push(snap);
    while stack.len() > MAX_UNDO || (stack.len() > 1 && stack.iter().map(|s| s.html.len()).sum::<usize>() > MAX_UNDO_BYTES) {
        stack.remove(0);
    }
}

// ----- caret movement -----

/// `p` moved a character or word, or to the start or end of its block.
pub(crate) fn moved(dom: &Dom, host: NodeId, p: Point, key: &str, word: bool) -> Point {
    let forward = matches!(key, "ArrowRight" | "ArrowDown" | "End");
    let p = text_point(dom, p);
    if matches!(key, "Home" | "End" | "ArrowUp" | "ArrowDown") {
        let block = block_of(dom, host, p.node);
        let lv = leaves(dom, block);
        let edge = if forward { lv.last().map(|&l| end_of(dom, l)) } else { lv.first().map(|&l| start_of(dom, l)) };
        let edge = edge.map_or(p, |e| text_point(dom, e));
        if edge != p || !key.starts_with("Arrow") { return edge; }
        let next = if forward { next_leaf(dom, host, p) } else { prev_leaf(dom, host, p) };
        return next.map_or(p, |l| text_point(dom, if forward { end_of(dom, l) } else { start_of(dom, l) }));
    }
    if let Some(s) = dom.character_data(p.node).filter(|_| is_text(dom, p.node)) {
        let units = step(s, p.offset, forward, word);
        if units > 0 { return Point::new(p.node, if forward { p.offset + units } else { p.offset - units }); }
    }
    let Some(leaf) = (if forward { next_leaf(dom, host, p) } else { prev_leaf(dom, host, p) }) else { return p };
    let same = block_of(dom, host, leaf) == block_of(dom, host, p.node);
    if let Some(s) = dom.character_data(leaf).filter(|_| is_text(dom, leaf)) {
        let len = length(dom, leaf);
        let units = if same { step(s, if forward { 0 } else { len }, forward, word) } else { 0 };
        return Point::new(leaf, if forward { units } else { len - units });
    }
    if forward { end_of(dom, leaf) } else { start_of(dom, leaf) }
}

/// The caret closest to `(x, y)` (viewport px) among the host's laid-out text.
pub(crate) fn caret_at(h: &WebHost, host: NodeId, x: f32, y: f32) -> Option<Point> {
    let tree = &h.paint_tree;
    let (x, y) = (x + tree.viewport_scroll.x, y + tree.viewport_scroll.y);
    let dom = &h.page.dom;
    let mut best: Option<(f32, f32, NodeId, f32, usize, usize)> = None;
    let mut seen: HashMap<NodeId, usize> = HashMap::new();
    for b in &tree.nodes {
        for line in &b.lines {
            for item in &line.items {
                let LineItem::Text(tf) = item else { continue };
                let Some(n) = tf.node.and_then(|l| crate::tree_build::dom_node(l, &h.owners)) else { continue };
                if !dom.contains(host, n) { continue; }
                let units = tf.text.encode_utf16().count();
                let before = *seen.entry(n).or_default();
                *seen.get_mut(&n).unwrap() += units;
                let r = tf.rect;
                let dy = if y < r.y { r.y - y } else if y > r.y + r.height { y - r.y - r.height } else { 0.0 };
                let dx = if x < r.x { r.x - x } else if x > r.x + r.width { x - r.x - r.width } else { 0.0 };
                let frac = if r.width > 0.0 { ((x - r.x) / r.width).clamp(0.0, 1.0) } else { 0.0 };
                if best.is_none_or(|(by, bx, ..)| (dy, dx) < (by, bx)) { best = Some((dy, dx, n, frac, before, units)); }
            }
        }
    }
    let (_, _, n, frac, before, units) = best?;
    let total = length(dom, n);
    let laid = seen.get(&n).copied().unwrap_or(units).max(1);
    let at = ((before as f32 + frac * units as f32) * total as f32 / laid as f32).round() as usize;
    let s = dom.character_data(n).unwrap_or_default();
    Some(Point::new(n, s[..byte_at16(s, at.min(total))].encode_utf16().count()))
}

// ----- events -----

/// One `InputEvent`'s fields.
#[derive(Clone, Copy)]
pub(crate) struct InputInit<'a> {
    pub kind: &'a str,
    pub input_type: &'a str,
    pub data: Option<&'a str>,
    pub composing: bool,
    pub cancelable: bool,
    pub transfer: JsValue,
}
impl<'a> InputInit<'a> {
    pub(crate) fn new(input_type: &'a str, data: Option<&'a str>) -> Self {
        Self { kind: "beforeinput", input_type, data, composing: false, cancelable: true, transfer: JsValue::NULL }
    }
}

fn dispatch_rooted(cx: &mut JsContext, target: JsValue, event: JsValue) -> JsResult<bool> {
    let mark = cx.root_mark();
    cx.root(target);
    cx.root(event);
    let result = dispatch(cx, target, event);
    cx.root_reset(mark);
    result
}

/// Fires an `InputEvent` at `target`; whether it was not canceled. It carries the selection
/// as its target ranges.
pub(crate) fn input_event(cx: &mut JsContext, target: NodeId, init: &InputInit<'_>) -> JsResult<bool> {
    let (t, ev) = with_host(cx, |vm, h| {
        let (_, ev) = h.new_event(vm, "InputEvent", LiveEvent::new(init.kind, true, init.cancelable, JsValue::NULL));
        let obj = ev.as_obj().unwrap();
        let it = vm.new_string(init.input_type);
        field(vm, obj, "inputType", it);
        let data = init.data.map_or(JsValue::NULL, |d| vm.new_string(d));
        field(vm, obj, "data", data);
        field(vm, obj, "isComposing", JsValue::from_bool(init.composing));
        field(vm, obj, "dataTransfer", init.transfer);
        if let (Some(key), Some((_, r))) = (h.sub.edit.ranges_key, selected(h)) {
            let range = crate::editable_js::static_range(vm, h, r);
            vm.define_value(obj, key, range, PropFlags::HIDDEN);
        }
        Ok((h.wrap_node(vm, target), ev))
    })?;
    dispatch_rooted(cx, t, ev)
}

/// Fires a plain or `CompositionEvent` (with `data`) at `target`, the document when `None`.
pub(crate) fn simple_event(cx: &mut JsContext, target: Option<NodeId>, kind: &str, class: &str, data: Option<&str>) -> JsResult<bool> {
    let (t, ev) = with_host(cx, |vm, h| {
        let bubbles = kind != "selectionchange";
        let (_, ev) = h.new_event(vm, class, LiveEvent::new(kind, bubbles, kind == "compositionstart", JsValue::NULL));
        if let Some(d) = data { let d = vm.new_string(d); field(vm, ev.as_obj().unwrap(), "data", d); }
        Ok((h.wrap_node(vm, target.unwrap_or(h.page.doc)), ev))
    })?;
    dispatch_rooted(cx, t, ev)
}

/// Runs `op` and the events after it: mutation observers, `selectionchange` and `input`
/// (no `input` without `init`). Whether the DOM changed.
pub(crate) fn run_op(cx: &mut JsContext, host: NodeId, mode: EditableMode, op: EditOp<'_>, init: Option<&InputInit<'_>>) -> JsResult<bool> {
    if !with_host(cx, |vm, h| apply(vm, h, host, mode, op))? { return Ok(false); }
    crate::custom_elements_js::mutated(cx, JsValue::UNDEFINED)?;
    simple_event(cx, None, "selectionchange", "Event", None)?;
    if let Some(init) = init {
        input_event(cx, host, &InputInit { kind: "input", cancelable: false, ..*init })?;
    }
    Ok(true)
}

/// A user edit: `beforeinput`, then the edit unless a listener canceled it or moved the host.
pub(crate) fn user_edit(cx: &mut JsContext, host: NodeId, op: EditOp<'_>, init: &InputInit<'_>) -> JsResult<bool> {
    if !input_event(cx, host, init)? { return Ok(false); }
    let mode = with_host(cx, |_, h| Ok(editing_host(h, host).filter(|(x, _)| *x == host).map(|(_, m)| m)))?;
    match mode { Some(mode) => run_op(cx, host, mode, op, Some(init)), None => Ok(false) }
}
