#![forbid(unsafe_code)]
//! The Clipboard API: `ClipboardEvent` with its `DataTransfer` (`DataTransferItemList`,
//! `DataTransferItem`), the user's copy, cut and paste, `ClipboardItem` and
//! `navigator.clipboard.{readText,writeText,read,write}`.
//!
//! A copy or cut event's `DataTransfer` is read-write: a listener that sets data and cancels the
//! event decides what is written. A paste event's is read-only, holding the clipboard with its
//! HTML sanitised. Both are protected (empty to script) once dispatch ends.
//! `navigator.clipboard` exists only in secure contexts; a write needs transient user activation
//! (5 s), a read that and the `ClipboardReadPolicy`'s leave, then the host's answer, which
//! `PageSession::step_edit` delivers. Nothing here runs per frame; a pending read is polled once
//! per turn.
use crate::editable::{self, EditOp, EditableMode, InputInit};
use crate::fetch_js::Capability;
use crate::blob_js::{alloc_blob, BlobData};
use crate::js_host::HostClass;
use std::sync::atomic::{AtomicU64, Ordering};
use crate::js_host::{accessor, arg, field, install_interface, nonconstructible, internal, method, own, host_parts, with_host, WebHost};
use crate::ranges::LiveRange;
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsValue, NativeCallback, ObjId};
use makepad_web_dom::{Dom, NodeHandle, NodeId};
use makepad_web_types::{ClipboardPayload, ClipboardReadPolicy};
use std::collections::{HashMap, VecDeque};

/// How long a user gesture lets a page use `navigator.clipboard`.
const ACTIVATION_MS: f64 = 5000.0;
const TYPES: [&str; 3] = ["text/plain", "text/html", "image/png"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode { ReadWrite, ReadOnly, DragOver, Protected }

impl Mode {
    fn readable(self) -> bool { matches!(self, Self::ReadWrite | Self::ReadOnly) }
}

#[derive(Clone, Copy)]
struct Drag {
    source: NodeHandle,
    target: Option<NodeHandle>,
    transfer: JsValue,
    id: u64,
    started: bool,
    accepted: bool,
}

struct DragListeners {
    add: JsValue,
    remove: JsValue,
    listener: JsValue,
}

pub(crate) struct Transfer {
    mode: Mode,
    data: Vec<(String, String)>,
    files: Vec<ObjId>,
    drop_effect: String,
    effect_allowed: String,
}

crate::js_host::class_group!(Classes {
    transfer: "DataTransfer", list: "DataTransferItemList",
    item: "DataTransferItem", clip_item: "ClipboardItem",
});

struct PendingRead { id: u64, cap: Capability, items: bool }

struct PendingPaste {
    id: u64,
    document: NodeHandle,
    focus: Option<NodeHandle>,
    fallback: ClipboardPayload,
}

// Browser tabs share a ClipboardHost. Page-local object ids collide across sessions.
fn read_id() -> u64 {
    static NEXT_READ: AtomicU64 = AtomicU64::new(1);
    NEXT_READ.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
pub(crate) struct ClipboardState {
    classes: Option<Classes>,
    transfers: HashMap<u64, Transfer>,
    /// Parallel to the VM-traced internal slots holding each Blob or Promise<Blob>.
    items: HashMap<u64, Vec<String>>,
    reads: Vec<PendingRead>,
    pastes: VecDeque<PendingPaste>,
    drag: Option<Drag>,
    listeners: Option<DragListeners>,
}

impl ClipboardState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool {
        self.classes.is_some_and(|k| k.contains(c))
    }
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for r in &self.reads { r.cap.trace(tr); }
        if let Some(drag) = self.drag { tr.mark_value(drag.transfer); }
        if let Some(l) = &self.listeners {
            for v in [l.add, l.remove, l.listener] { tr.mark_value(v); }
        }
    }
    pub(crate) fn trace_object(&self, class: HostClassId, id: u64, tr: &mut GcTracer<'_>) {
        if self.classes.is_some_and(|k| k.transfer == class) {
            for &file in self.transfers.get(&id).into_iter().flat_map(|t| &t.files) { tr.mark_obj(file); }
        }
    }
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let Some(k) = self.classes else { return };
        if class == k.transfer { self.transfers.remove(&id); }
        if class == k.clip_item { self.items.remove(&id); }
    }
    pub(crate) fn shutdown(&mut self) { self.reads.clear(); self.pastes.clear(); self.drag = None; }
    pub(crate) fn has_pending_reads(&self) -> bool { !self.reads.is_empty() || !self.pastes.is_empty() }
}

fn classes(h: &WebHost) -> Classes { h.sub.edit.clip.classes.expect("clipboard classes installed") }
fn dyn_id(vm: &Vm, v: JsValue, class: HostClassId) -> Option<u64> {
    let (class_id, data_id) = vm.host_data(v.as_obj()?)?;
    (class_id == class).then_some(data_id)
}
fn alloc(vm: &mut Vm, h: &WebHost, class: HostClassId, proto: &str, id: u64, internal: Vec<JsValue>) -> JsValue {
    JsValue::from_obj(vm.alloc_host_object(Some(h.proto(vm, proto)), class, id, internal))
}
fn strings(vm: &mut Vm, list: &[&str]) -> JsValue {
    let values = list.iter().map(|s| vm.new_string(s)).collect();
    JsValue::from_obj(vm.new_array(values))
}
fn format_key(f: &str) -> String {
    match f.trim().to_ascii_lowercase().as_str() { "text" => "text/plain".into(), "url" => "text/uri-list".into(), other => other.into() }
}

/// A new `DataTransfer` over `data`.
fn new_transfer(vm: &mut Vm, h: &mut WebHost, mode: Mode, data: Vec<(String, String)>) -> (JsValue, u64) {
    let id = h.fresh_id();
    h.sub.edit.clip.transfers.insert(id, Transfer { mode, data, files: Vec::new(), drop_effect: "none".into(), effect_allowed: "uninitialized".into() });
    (alloc(vm, h, classes(h).transfer, "DataTransfer", id, vec![]), id)
}
fn transfer_id(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| dyn_id(vm, t, classes(h).transfer).ok_or_else(|| vm.type_error("Illegal invocation")))
}
/// The page-visible flavours of a clipboard payload, its HTML sanitised.
fn payload_data(vm: &mut Vm, h: &mut WebHost, p: &ClipboardPayload) -> JsResult<Vec<(String, String)>> {
    let mut data = Vec::new();
    if let Some(t) = &p.text { data.push(("text/plain".into(), t.clone())); }
    if let Some(markup) = &p.html { data.push(("text/html".into(), crate::editable_cmd::sanitize_html(vm, h, markup)?)); }
    Ok(data)
}
fn attach_png(vm: &mut Vm, h: &mut WebHost, id: u64, png: Option<Vec<u8>>) {
    if let Some(bytes) = png {
        let mut blob = BlobData::new(bytes, "image/png");
        blob.name = Some("image.png".into());
        let file = alloc_blob(vm, h, blob).as_obj().unwrap();
        h.sub.edit.clip.transfers.get_mut(&id).unwrap().files.push(file);
    }
}

fn transfer_payload(vm: &Vm, h: &WebHost, t: &Transfer) -> ClipboardPayload {
    let get = |k: &str| t.data.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
    let png = t.files.iter().filter_map(|&f| crate::blob_js::as_file(vm, h, JsValue::from_obj(f)))
        .find(|(_, b)| b.mime == "image/png").and_then(|(_, b)| b.bytes().ok().map(std::borrow::Cow::into_owned));
    ClipboardPayload { text: get("text/plain"), html: get("text/html"), png }
}

// ----- the user's copy, cut and paste -----

fn escape(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") }
fn slice16(s: &str, a: usize, b: usize) -> &str { &s[editable::byte_at16(s, a)..editable::byte_at16(s, b)] }

/// The markup of what `r` covers: whole nodes as they are, cut text escaped.
fn range_html(dom: &Dom, r: LiveRange) -> String {
    use std::cmp::Ordering::{Greater, Less};
    use crate::ranges::compare;
    let mut out = String::new();
    let root = crate::ranges::common(dom, r.start.node, r.end.node);
    if let Some(s) = dom.character_data(root) { return escape(slice16(s, r.start.offset, r.end.offset)); }
    let mut n = dom.first_child(root);
    while let Some(c) = n {
        let (s, e) = (editable::start_of(dom, c), editable::end_of(dom, c));
        let next = editable::skip(dom, root, c);
        if compare(dom, e, r.start) != Greater || compare(dom, s, r.end) != Less { n = next; continue; }
        let inside = compare(dom, s, r.start) != Less && compare(dom, e, r.end) != Greater;
        match dom.character_data(c).filter(|_| dom.node(c).is_some_and(|x| x.is_text())) {
            Some(data) => {
                let a = if c == r.start.node { r.start.offset } else { 0 };
                let b = if c == r.end.node { r.end.offset } else { crate::ranges::length(dom, c) };
                out.push_str(&escape(slice16(data, a, b)));
                n = next;
            }
            None if inside => { out.push_str(&dom.serialize_html(c)); n = next; }
            None => n = dom.next_in_tree_order(root, c),
        }
    }
    out
}

/// What the selection would copy, or `None` when it is collapsed.
fn selection_payload(h: &mut WebHost) -> Option<ClipboardPayload> {
    if let Some(n) = focused_field(h) {
        if h.page.dom.element_data(n).is_some_and(|e| e.is_html("input")
            && crate::form_build::input_type(e) == "password") { return None; }
        let value = crate::form_build::control_value(&h.page.dom, n);
        let (a, b) = crate::form_build::text_selection(h, n, &value);
        return (a != b).then(|| ClipboardPayload::text(slice16(&value, a.min(b), a.max(b))));
    }
    let (_, r) = editable::selected(h).filter(|(_, r)| r.start != r.end)?;
    h.ensure_layout_for_js();
    let text = crate::cssom_extra::selection_to_string_transformed(h, r);
    Some(ClipboardPayload { text: Some(text), html: Some(range_html(&h.page.dom, r)), png: None })
}

fn focused_field(h: &WebHost) -> Option<NodeId> {
    h.input.focus.filter(|&n| h.page.dom.element_data(n).is_some_and(crate::form_build::is_text_control))
}

fn cut_field(cx: &mut JsContext, n: NodeId) -> JsResult<()> {
    let selected_value = |h: &WebHost| {
        if focused_field(h) != Some(n) || crate::dom_adapter::is_disabled(&h.page.dom, n)
            || h.page.dom.has_attr(n, "readonly") { return None; }
        let value = crate::form_build::control_value(&h.page.dom, n);
        let (a, b) = crate::form_build::text_selection(h, n, &value);
        (a != b).then_some(value)
    };
    let init = InputInit::new("deleteByCut", None);
    if with_host(cx, |_, h| Ok(selected_value(h).is_some()))? && editable::input_event(cx, n, &init)? {
        let changed = with_host(cx, |_, h| {
            let Some(mut value) = selected_value(h) else { return Ok(false) };
            crate::form_build::replace_selection(h, n, &mut value, "");
            let Some(form) = h.page.dom.form_state_mut(n) else { return Ok(false) };
            form.value = Some(value);
            h.dirty.layout = true;
            Ok(true)
        })?;
        if changed {
            editable::input_event(cx, n, &InputInit { kind: "input", cancelable: false, ..init })?;
        }
    }
    Ok(())
}

fn write_host(vm: &mut Vm, h: &mut WebHost, doc: NodeId, payload: ClipboardPayload) -> JsResult<()> {
    let Some(host) = h.config.clipboard_host.clone() else {
        return Err(h.dom_exception(vm, "NotAllowedError", "There is no clipboard"));
    };
    if payload.byte_len() > PageSession::MAX_CLIPBOARD_BYTES {
        return Err(h.dom_exception(vm, "DataError", "Clipboard payload exceeds 256 MiB"));
    }
    let origin = h.document_origin(doc).to_string();
    host.write(&origin, payload).map_err(|e| h.dom_exception(vm, "DataError", &e))
}

/// Fires `copy`, `cut` or `paste` (with `paste`'s payload) and does what it asks. A paste into a
/// text field is handed back as text.
pub(crate) fn clipboard_event(cx: &mut JsContext, kind: &str, mut paste: Option<ClipboardPayload>) -> JsResult<Option<String>> {
    let (target, event, id, doc) = with_host(cx, |vm, h| {
        if paste.as_ref().is_some_and(|p| p.byte_len() > PageSession::MAX_CLIPBOARD_BYTES) {
            return Err(h.dom_exception(vm, "DataError", "Clipboard payload exceeds 256 MiB"));
        }
        let data = match &paste { Some(p) => payload_data(vm, h, p)?, None => Vec::new() };
        let (dt, id) = new_transfer(vm, h, if paste.is_some() { Mode::ReadOnly } else { Mode::ReadWrite }, data);
        attach_png(vm, h, id, paste.as_mut().and_then(|p| p.png.take()));
        let (_, ev) = h.new_event(vm, "ClipboardEvent", crate::events_js::LiveEvent::new(kind, true, true, JsValue::NULL));
        field(vm, ev.as_obj().unwrap(), "clipboardData", dt);
        let dom = &h.page.dom;
        let target = h.input.focus.or_else(|| editable::selected(h).map(|(_, r)| r.start.node)
            .map(|n| if dom.element_data(n).is_some() { n } else { dom.parent(n).unwrap_or(n) }))
            .unwrap_or(crate::ranges::selection_doc(h));
        let doc = dom.composed_root(target);
        Ok((h.wrap_node(vm, target), ev, id, doc))
    })?;
    cx.root(target);
    cx.root(event);
    let allowed = crate::events_js::dispatch(cx, target, event);
    let data = with_host(cx, |vm, h| {
        h.sub.edit.clip.transfers.get_mut(&id).unwrap().mode = Mode::Protected;
        let t = &h.sub.edit.clip.transfers[&id];
        Ok((kind != "paste" && matches!(allowed, Ok(false))).then(|| transfer_payload(vm, h, t)))
    })?;
    let allowed = allowed?;
    if kind != "paste" {
        let (copied, cut_host) = with_host(cx, |vm, h| {
            let payload = match data { Some(p) => Some(p), None => selection_payload(h) };
            let copied = payload.filter(|p| !p.is_empty()).is_some_and(|p| write_host(vm, h, doc, p).is_ok());
            let host = editable::selected(h).filter(|(_, r)| r.start != r.end)
                .and_then(|(_, r)| editable::editing_host(h, r.start.node).filter(|(x, _)| h.page.dom.contains(*x, r.end.node)));
            Ok((copied, (focused_field(h), host)))
        })?;
        // A cut removes only what it put on the clipboard: a password's selection, or any with no
        // clipboard to take it, stays.
        if allowed && kind == "cut" && copied {
            if let (Some(n), _) = cut_host {
                cut_field(cx, n)?;
            } else if let (_, Some((host, _))) = cut_host {
                editable::user_edit(cx, host, EditOp::DeleteSelection, &InputInit::new("deleteByCut", None))?;
            }
        }
        return Ok(None);
    }
    let Some(payload) = paste.filter(|_| allowed) else { return Ok(None) };
    if with_host(cx, |_, h| Ok(focused_field(h).is_some()))? { return Ok(payload.text); }
    let focus = with_host(cx, |_, h| Ok(h.input.focus.and_then(|f| editable::editing_host(h, f)).or_else(|| {
        h.sub.edit.design_docs.contains(&h.page.doc).then(|| editable::document_element(&h.page.dom, h.page.doc)).flatten().and_then(|d| editable::editing_host(h, d))
    })))?;
    let Some((host, mode)) = focus else { return Ok(payload.text) };
    let (transfer, input_id, data) = with_host(cx, |vm, h| {
        let t = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
        let data = std::mem::take(&mut t.data);
        let files = std::mem::take(&mut t.files);
        let (transfer, input_id) = new_transfer(vm, h, Mode::ReadOnly, data.clone());
        h.sub.edit.clip.transfers.get_mut(&input_id).unwrap().files = files;
        Ok((transfer, input_id, data))
    })?;
    let html = data.iter().find(|(f, _)| f == "text/html").map(|(_, v)| v.as_str()).filter(|_| mode == EditableMode::True);
    let text = payload.text.as_deref().unwrap_or("");
    let op = match html { Some(markup) => EditOp::Html(markup), None => EditOp::Text(text) };
    let init = InputInit { transfer, ..InputInit::new("insertFromPaste", html.is_none().then_some(text)) };
    cx.root(transfer);
    if html.is_none() && text.is_empty() { return Ok(None); }
    let result = editable::user_edit(cx, host, op, &init);
    with_host(cx, |_, h| {
        h.sub.edit.clip.transfers.get_mut(&input_id).unwrap().mode = Mode::Protected;
        Ok(())
    })?;
    result?;
    Ok(None)
}

impl PageSession {
    /// Aggregate ceiling across all flavours on both sides of the browser clipboard bridge.
    pub const MAX_CLIPBOARD_BYTES: usize = 256 << 20;

    /// Ordinary platform paste supplies just text. Ask for the other representations only
    /// with the document's clipboard-read grant, preserving the text if the read is refused.
    pub(crate) fn paste(&mut self, payload: ClipboardPayload, events: &mut Events) {
        let h = &mut self.host;
        if payload.html.is_none() && payload.png.is_none() && h.config.clipboard_read_policy != ClipboardReadPolicy::DenyAll {
            let focus = h.input.focus;
            let doc = focus.map_or(h.page.doc, |n| h.page.dom.composed_root(n));
            if let Some(host) = h.config.clipboard_host.as_ref().filter(|_| h.doc_policy(doc).secure && h.policy_allows(doc, "clipboard-read")) {
                let id = read_id();
                if host.request_read(&h.document_origin(doc).to_string(), id).is_ok() {
                    let dom = &h.page.dom;
                    h.sub.edit.clip.pastes.push_back(PendingPaste { id, document: dom.handle(doc).unwrap(),
                        focus: focus.and_then(|n| dom.handle(n)), fallback: payload });
                    return;
                }
            }
        }
        self.clipboard_input("paste", Some(payload), events);
    }

    /// The user's copy, cut or paste.
    pub(crate) fn clipboard_input(&mut self, kind: &str, paste: Option<ClipboardPayload>, events: &mut Events) {
        let typed = self.run_edit(events, |cx| clipboard_event(cx, kind, paste)).flatten();
        if let Some(text) = typed.filter(|t| !t.is_empty()) {
            self.insert_control_text(&text, "insertFromPaste", events);
        }
    }

    /// Settles the `navigator.clipboard` reads the host has answered.
    pub(crate) fn step_edit(&mut self, events: &mut Events) {
        self.step_pickers(events);
        if !self.host.sub.edit.unowned_controls.is_empty() {
            let controls = std::mem::take(&mut self.host.sub.edit.unowned_controls);
            if let Some(js) = &mut self.js {
                let result = js.with_context(Some(&mut self.host), |cx| with_host(cx, |vm, h| {
                    for handle in controls { editable::attach_history(vm, h, handle); }
                    Ok(())
                }));
                if let Err(e) = result { self.report_error(e); }
            }
        }
        if !self.host.sub.edit.clip.has_pending_reads() { return; }
        let Some(host) = self.host.config.clipboard_host.clone() else { return };
        while let Some(paste) = self.host.sub.edit.clip.pastes.front() {
            let Some(answer) = host.poll_read(paste.id) else { break };
            let paste = self.host.sub.edit.clip.pastes.pop_front().unwrap();
            let h = &self.host;
            let dom = &h.page.dom;
            let doc = h.input.focus.map_or(h.page.doc, |n| dom.composed_root(n));
            if dom.resolve(paste.document) != Some(doc) || !h.is_active_doc(doc)
                || h.input.focus.and_then(|n| dom.handle(n)) != paste.focus { continue; }
            let payload = answer.ok().filter(|p| p.byte_len() <= Self::MAX_CLIPBOARD_BYTES
                && (p.html.is_some() || p.png.is_some()) && h.policy_allows(doc, "clipboard-read")
                && p.text.as_deref().unwrap_or("") == paste.fallback.text.as_deref().unwrap_or(""))
                .unwrap_or(paste.fallback);
            self.clipboard_input("paste", Some(payload), events);
        }
        if self.host.sub.edit.clip.reads.is_empty() { return; }
        let mut ready = Vec::new();
        self.host.sub.edit.clip.reads.retain(|r| match host.poll_read(r.id) {
            Some(answer) => { ready.push((r.cap, r.items, answer)); false }
            None => true,
        });
        if ready.is_empty() { return; }
        self.run_edit(events, |cx| {
            for (cap, _, _) in &ready { cap.root(cx); }
            for (cap, items, answer) in ready {
                // The document that asked is gone: the promise never settles.
                if !with_host(cx, |_, h| Ok(h.frame_task_live(cap.owner())))? { continue; }
                // In the window that asked: nothing of the page's may reach a frame of another origin.
                crate::frames::with_frame(cx, Some(cap.owner().frame), |cx| {
                let value = with_host(cx, |vm, h| match answer {
                    Err(e) => Err(h.dom_exception(vm, "NotAllowedError", &e)),
                    Ok(p) if p.byte_len() > Self::MAX_CLIPBOARD_BYTES =>
                        Err(h.dom_exception(vm, "DataError", "Clipboard payload exceeds 256 MiB")),
                    Ok(p) if items => {
                        let mut flavours = Vec::new();
                        if let Some(t) = p.text { flavours.push(("text/plain".to_string(), t.into_bytes())); }
                        if let Some(m) = p.html { flavours.push(("text/html".to_string(), crate::editable_cmd::sanitize_html(vm, h, &m)?.into_bytes())); }
                        if let Some(png) = p.png { flavours.push(("image/png".to_string(), png)); }
                        let (names, data) = flavours.into_iter().map(|(ty, bytes)| {
                            let blob = alloc_blob(vm, h, BlobData::new(bytes, &ty));
                            (ty, blob)
                        }).unzip();
                        let item = clipboard_item(vm, h, names, data);
                        Ok(JsValue::from_obj(vm.new_array(vec![item])))
                    }
                    Ok(p) => Ok(vm.new_string(p.text.as_deref().unwrap_or(""))),
                });
                cap.settle(cx, value)
                })?;
            }
            Ok(())
        });
    }
}

// A drag takes the native move/up path only after a primary press on a draggable.
// Keep the two pristine listener methods: author overrides must never see the callbacks.
impl PageSession {
    pub(crate) fn press_drag(&mut self, node: NodeId, events: &mut Events) {
        let dom = &self.host.page.dom;
        let source = std::iter::once(node).chain(dom.ancestors(node)).find(|&n|
            dom.get_attr(n, "draggable").is_some_and(|v| v.eq_ignore_ascii_case("true")))
            .and_then(|n| dom.handle(n));
        if source.is_none() && self.host.sub.edit.clip.drag.is_none() { return; }
        self.run_edit(events, |cx| {
            let active = with_host(cx, |vm, h| {
                let active = h.sub.edit.clip.drag.take().is_some();
                if let Some(source) = source {
                    let (transfer, id) = new_transfer(vm, h, Mode::Protected, Vec::new());
                    h.sub.edit.clip.drag = Some(Drag { source, target: None, transfer, id, started: false, accepted: false });
                }
                Ok(active)
            })?;
            if active != source.is_some() { drag_listen(cx, source.is_some())?; }
            Ok(())
        });
    }
}

fn drag_listen(cx: &mut JsContext, add: bool) -> JsResult<()> {
    let (method, listener) = with_host(cx, |_, h| {
        let l = h.sub.edit.clip.listeners.as_ref().unwrap();
        Ok((if add { l.add } else { l.remove }, l.listener))
    })?;
    for kind in ["mousemove", "mouseup"] {
        let kind = cx.vm.new_string(kind);
        cx.call(method, JsValue::from_obj(cx.vm.global), &[kind, listener, JsValue::TRUE])?;
    }
    Ok(())
}

fn drag_event(cx: &mut JsContext, drag: Drag, target: NodeHandle, kind: &str, x: JsValue, y: JsValue) -> JsResult<bool> {
    let Some((node, event)) = with_host(cx, |vm, h| {
        let Some(n) = h.page.dom.resolve(target).filter(|&n| h.is_in_active_doc(n)) else { return Ok(None) };
        let data = h.sub.edit.clip.transfers.get_mut(&drag.id).unwrap();
        data.mode = match kind { "dragstart" => Mode::ReadWrite, "drop" => Mode::ReadOnly, _ => Mode::DragOver };
        let mut live = crate::events_js::LiveEvent::new(kind, true, !matches!(kind, "dragend" | "dragleave"), JsValue::NULL);
        live.event.composed = true;
        let (_, ev) = h.new_event(vm, "DragEvent", live);
        let obj = ev.as_obj().unwrap();
        field(vm, obj, "dataTransfer", drag.transfer);
        field(vm, obj, "clientX", x);
        field(vm, obj, "clientY", y);
        Ok(Some((h.wrap_node(vm, n), ev)))
    })? else { return Ok(true) };
    cx.root(node);
    cx.root(event);
    let allowed = crate::events_js::dispatch(cx, node, event);
    with_host(cx, |_, h| {
        h.sub.edit.clip.transfers.get_mut(&drag.id).unwrap().mode = Mode::Protected;
        Ok(())
    })?;
    allowed
}

fn drag_pointer(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let ev = arg(a, 0);
    let Some((mut drag, target, up)) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, ev, HostClass::Event)?;
        let live = &h.live_events[&id];
        if !live.trusted { return Ok(None); }
        let Some(drag) = h.sub.edit.clip.drag else { return Ok(None) };
        let target = live.path().first().and_then(|step| h.page.dom.handle(step.node));
        Ok(Some((drag, target, live.event.event_type == "mouseup" || h.input.buttons & 1 == 0)))
    })? else { return Ok(JsValue::UNDEFINED) };
    cx.root(drag.transfer);
    let obj = ev.as_obj().unwrap();
    let (x, y) = (own(cx.vm, obj, "clientX"), own(cx.vm, obj, "clientY"));
    let keep = if up {
        if drag.started {
            if let Some(n) = target.filter(|&n| drag.accepted && Some(n) == drag.target) {
                drag_event(cx, drag, n, "drop", x, y)?;
            }
            drag_event(cx, drag, drag.source, "dragend", x, y)?;
        }
        false
    } else if let Some(n) = target {
        if !drag.started {
            drag.started = drag_event(cx, drag, drag.source, "dragstart", x, y)?;
        }
        if drag.started {
            if drag.target != Some(n) {
                if let Some(old) = drag.target { drag_event(cx, drag, old, "dragleave", x, y)?; }
                drag_event(cx, drag, n, "dragenter", x, y)?;
                drag.target = Some(n);
            }
            drag.accepted = !drag_event(cx, drag, n, "dragover", x, y)?;
        }
        drag.started
    } else { false };
    with_host(cx, |_, h| { h.sub.edit.clip.drag = keep.then_some(drag); Ok(()) })?;
    if !keep { drag_listen(cx, false)?; }
    Ok(JsValue::UNDEFINED)
}

/// Copies or cuts through `document.execCommand`, which needs transient user activation.
pub(crate) fn exec_clipboard(cx: &mut JsContext, kind: &str) -> JsResult<bool> {
    let active = with_host(cx, |_, h| Ok(h.clock.now() - h.sub.edit.st.last_user_activation_ms <= ACTIVATION_MS))?;
    if !active { return Ok(false); }
    clipboard_event(cx, kind, None)?;
    Ok(true)
}

// ----- navigator.clipboard -----

/// The document that calls `navigator.clipboard`, when it may use the clipboard now (`read`: and
/// read it): its own security and the policies of the frames above it decide, not the page's.
fn gate(vm: &mut Vm, h: &mut WebHost, read: bool) -> JsResult<NodeId> {
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    if doc != h.page.doc && !h.doc_policy(doc).secure {
        return Err(h.dom_exception(vm, "NotAllowedError", "The clipboard needs a secure context"));
    }
    if !h.policy_allows(doc, if read { "clipboard-read" } else { "clipboard-write" }) {
        return Err(h.dom_exception(vm, "NotAllowedError", "The permissions policy of this document does not allow it"));
    }
    if h.clock.now() - h.sub.edit.st.last_user_activation_ms > ACTIVATION_MS {
        return Err(h.dom_exception(vm, "NotAllowedError", "Clipboard access needs a user gesture"));
    }
    if read && h.config.clipboard_read_policy == ClipboardReadPolicy::DenyAll {
        return Err(h.dom_exception(vm, "NotAllowedError", "Reading the clipboard is not allowed"));
    }
    Ok(doc)
}

fn clipboard_write(cx: &mut JsContext, payload: JsResult<ClipboardPayload>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = payload.and_then(|p| with_host(cx, |vm, h| { let doc = gate(vm, h, false)?; write_host(vm, h, doc, p)?; Ok(JsValue::UNDEFINED) }));
    cap.settle(cx, result)
}

fn clipboard_read(cx: &mut JsContext, items: bool) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        let (vm, h) = host_parts(cx)?;
        let doc = gate(vm, h, true)?;
        let Some(host) = h.config.clipboard_host.clone() else {
            return Err(h.dom_exception(vm, "NotAllowedError", "There is no clipboard"));
        };
        let id = read_id();
        host.request_read(&h.document_origin(doc).to_string(), id).map_err(|e| h.dom_exception(vm, "NotAllowedError", &e))?;
        h.sub.edit.clip.reads.push(PendingRead { id, cap, items });
        Ok(())
    })
}

fn clipboard_item(vm: &mut Vm, h: &mut WebHost, names: Vec<String>, data: Vec<JsValue>) -> JsValue {
    let id = h.fresh_id();
    h.sub.edit.clip.items.insert(id, names);
    alloc(vm, h, classes(h).clip_item, "ClipboardItem", id, data)
}

/// Convert strings and Blob slices once when the promised representation becomes available.
fn as_blob(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let mime = cx.to_string(arg(a, 0))?.to_string();
    let value = arg(a, 1);
    let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, value, HostClass::Blob).and_then(|id| h.host_blobs.get(&id)).cloned()))?;
    let mut blob = match blob {
        Some(blob) => blob,
        None => BlobData::new(cx.to_string(value)?.as_bytes().to_vec(), &mime),
    };
    if blob.len() > PageSession::MAX_CLIPBOARD_BYTES { return Err(cx.vm.range_error("Clipboard item exceeds 256 MiB")); }
    blob.mime = mime;
    blob.name = None;
    with_host(cx, |vm, h| Ok(alloc_blob(vm, h, blob)))
}

fn map_promise(cx: &mut JsContext, promise: JsValue, cb: NativeCallback, args: &[JsValue]) -> JsResult<JsValue> {
    cx.root(promise);
    let cb = crate::transform_stream_js::bound(cx, cb, args);
    let then = with_host(cx, |vm, h| Ok(h.realm_intrinsics(vm).promise_then))?;
    let next = cx.call(JsValue::from_obj(then), promise, &[cb])?;
    Ok(cx.root(next))
}

fn write_items(cx: &mut JsContext, list: JsValue) -> JsResult<JsValue> {
    let item = if list.is_object() { crate::js_host::prop(cx, list, "0")? } else { JsValue::UNDEFINED };
    cx.root(item);
    let (doc, all, values) = with_host(cx, |vm, h| {
        let doc = gate(vm, h, false)?;
        let id = dyn_id(vm, item, classes(h).clip_item).ok_or_else(|| vm.type_error("write() takes ClipboardItems"))?;
        let types = &h.sub.edit.clip.items[&id];
        if types.iter().any(|ty| !TYPES.contains(&ty.as_str())) {
            return Err(h.dom_exception(vm, "NotAllowedError", "Unsupported clipboard type"));
        }
        let values = (0..types.len()).map(|i| internal(vm, item, i)).collect();
        Ok((h.wrap_node(vm, doc), h.realm_intrinsics(vm).promise_all, values))
    })?;
    cx.root(doc);
    let array = JsValue::from_obj(cx.vm.new_array(values));
    cx.root(array);
    let all = cx.call(JsValue::from_obj(all), JsValue::from_obj(cx.vm.realm.promise_ctor), &[array])?;
    map_promise(cx, all, |cx, _, a| {
        let (doc, item, blobs) = (arg(a, 0), arg(a, 1), arg(a, 2));
        let types = with_host(cx, |vm, h| {
            let id = dyn_id(vm, item, classes(h).clip_item).ok_or_else(|| vm.type_error("Invalid ClipboardItem"))?;
            Ok(h.sub.edit.clip.items[&id].clone())
        })?;
        let mut payload = ClipboardPayload::default();
        for (i, ty) in types.iter().enumerate() {
            let value = cx.get_index(blobs, i)?;
            let blob = with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, value, HostClass::Blob)?;
                Ok(h.host_blobs[&id].clone())
            })?;
            if payload.byte_len().saturating_add(blob.len()) > PageSession::MAX_CLIPBOARD_BYTES {
                return Err(cx.vm.range_error("Clipboard payload exceeds 256 MiB"));
            }
            let bytes = with_host(cx, |vm, h| crate::blob_js::blob_bytes(vm, h, &blob))?;
            match ty.as_str() {
                "text/plain" => payload.text = Some(String::from_utf8_lossy(&bytes).into_owned()),
                "text/html" => payload.html = Some(String::from_utf8_lossy(&bytes).into_owned()),
                "image/png" => payload.png = Some(bytes.into_owned()),
                _ => return Err(cx.vm.type_error("Unsupported clipboard type")),
            }
        }
        let (vm, h) = host_parts(cx)?;
        let caller = h.node(vm, doc, HostClass::Node)?;
        if gate(vm, h, false)? != caller || !h.is_active_doc(caller) {
            return Err(h.dom_exception(vm, "NotAllowedError", "The calling document has changed"));
        }
        write_host(vm, h, caller, payload)?;
        Ok(JsValue::UNDEFINED)
    }, &[doc, item])
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.sub.edit.clip.classes = Some(Classes::register(vm));
    let et = h.proto(vm, "EventTarget");
    h.sub.edit.clip.listeners = Some(DragListeners {
        add: own(vm, et, "addEventListener"), remove: own(vm, et, "removeEventListener"),
        listener: JsValue::from_obj(vm.new_native_fn("", 1, drag_pointer, false)),
    });
    install_interface(vm, h, "ClipboardEvent", "Event", 0, |cx, _, a| {
        let ev = crate::events_js::construct_event(cx, a, "ClipboardEvent")?;
        let init = arg(a, 1);
        let data = if init.is_object() { crate::js_host::prop(cx, init, "clipboardData")? } else { JsValue::NULL };
        field(cx.vm, ev.as_obj().unwrap(), "clipboardData", if data.is_undefined() { JsValue::NULL } else { data });
        Ok(ev)
    });
    install_transfer(vm, h);
    let secure = own(vm, vm.global, "isSecureContext");
    if !vm.truthy(secure) { return; }
    let (ci, _) = install_interface(vm, h, "ClipboardItem", "", 0, |cx, _, a| {
        let record = arg(a, 0);
        if !record.is_object() { return Err(cx.vm.type_error("ClipboardItem needs a record of types")); }
        let mut names = Vec::new();
        let mut data = Vec::new();
        for atom in cx.mop_own_keys(record.as_obj().unwrap())? {
            if cx.vm.atoms.is_symbol(atom) { continue; }
            let key = cx.vm.atom_to_value(atom);
            let name = cx.to_string(key)?.to_ascii_lowercase();
            let v = cx.get_v(record, atom)?;
            let promise = Capability::from_result(cx, Ok(v))?;
            let ty = cx.vm.new_string(&name);
            data.push(map_promise(cx, promise, as_blob, &[ty])?);
            names.push(name);
        }
        if names.is_empty() { return Err(cx.vm.type_error("ClipboardItem requires at least one representation")); }
        with_host(cx, |vm, h| Ok(clipboard_item(vm, h, names, data)))
    });
    let supports = vm.new_native_fn("supports", 1, |cx, _, a| {
        let t = cx.to_string(arg(a, 0))?;
        Ok(JsValue::from_bool(TYPES.contains(&t.to_ascii_lowercase().as_str())))
    }, false);
    let ctor = own(vm, ci, "constructor").as_obj().unwrap();
    field(vm, ctor, "supports", JsValue::from_obj(supports));
    accessor(vm, ci, "types", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = dyn_id(vm, t, classes(h).clip_item).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let names: Vec<String> = h.sub.edit.clip.items[&id].clone();
        Ok(strings(vm, &names.iter().map(String::as_str).collect::<Vec<_>>()))
    })), None);
    accessor(vm, ci, "presentationStyle", Some(|cx, _, _| Ok(cx.vm.new_string("unspecified"))), None);
    method(vm, ci, "getType", 1, |cx, t, a| {
        let ty = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        Capability::run(cx, |cx| {
            let (vm, h) = host_parts(cx)?;
            let id = dyn_id(vm, t, classes(h).clip_item).ok_or_else(|| vm.type_error("Illegal invocation"))?;
            match h.sub.edit.clip.items[&id].iter().position(|k| *k == ty) {
                Some(index) => Ok(internal(vm, t, index)),
                None => Err(h.dom_exception(vm, "NotFoundError", "The item has no such type")),
            }
        })
    });
    let cp = nonconstructible(vm, h, "Clipboard", "EventTarget");
    method(vm, cp, "writeText", 1, |cx, _, a| {
        let text = cx.to_string(arg(a, 0)).map(|t| ClipboardPayload::text(t.to_string()));
        clipboard_write(cx, text)
    });
    method(vm, cp, "write", 1, |cx, _, a| {
        Capability::run(cx, |cx| write_items(cx, arg(a, 0)))
    });
    method(vm, cp, "readText", 0, |cx, _, _| clipboard_read(cx, false));
    method(vm, cp, "read", 0, |cx, _, _| clipboard_read(cx, true));
    let clipboard = vm.alloc_ordinary(Some(cp));
    crate::navigator_js::navigator_getter(vm, h, "clipboard", JsValue::from_obj(clipboard));
}

/// `dropEffect` (`drop`) or `effectAllowed`: read, or set to `value`.
fn effect(cx: &mut JsContext, t: JsValue, value: Option<JsValue>, drop: bool) -> JsResult<JsValue> {
    let id = transfer_id(cx, t)?;
    let value = match value { Some(v) => Some(cx.to_string(v)?.to_string()), None => None };
    let (vm, h) = host_parts(cx)?;
    let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
    let slot = if drop { &mut tr.drop_effect } else { &mut tr.effect_allowed };
    match value { Some(v) => { *slot = v; Ok(JsValue::UNDEFINED) } None => Ok(vm.new_string(slot)) }
}

fn install_transfer(vm: &mut Vm, h: &mut WebHost) {
    let (dt, _) = install_interface(vm, h, "DataTransfer", "", 0, |cx, _, _| {
        if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("DataTransfer requires new")); }
        with_host(cx, |vm, h| Ok(new_transfer(vm, h, Mode::ReadWrite, Vec::new()).0))
    });
    method(vm, dt, "getData", 1, |cx, t, a| {
        let id = transfer_id(cx, t)?;
        let key = format_key(&cx.to_string(arg(a, 0))?);
        let (vm, h) = host_parts(cx)?;
        let tr = &h.sub.edit.clip.transfers[&id];
        let v = if !tr.mode.readable() { None } else { tr.data.iter().find(|(f, _)| *f == key).map(|(_, v)| v.clone()) };
        Ok(vm.new_string(v.as_deref().unwrap_or("")))
    });
    method(vm, dt, "setData", 2, |cx, t, a| {
        let id = transfer_id(cx, t)?;
        let (key, value) = (format_key(&cx.to_string(arg(a, 0))?), cx.to_string(arg(a, 1))?.to_string());
        let (_, h) = host_parts(cx)?;
        let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
        if tr.mode == Mode::ReadWrite {
            tr.data.retain(|(f, _)| *f != key);
            tr.data.push((key, value));
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, dt, "clearData", 0, |cx, t, a| {
        let id = transfer_id(cx, t)?;
        let key = if arg(a, 0).is_undefined() { None } else { Some(format_key(&cx.to_string(arg(a, 0))?)) };
        let (_, h) = host_parts(cx)?;
        let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
        if tr.mode == Mode::ReadWrite { tr.data.retain(|(f, _)| key.as_ref().is_some_and(|k| k != f)); }
        Ok(JsValue::UNDEFINED)
    });
    accessor(vm, dt, "types", Some(|cx, t, _| {
        let id = transfer_id(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let tr = &h.sub.edit.clip.transfers[&id];
        let mut names: Vec<String> = if tr.mode == Mode::Protected { Vec::new() } else { tr.data.iter().map(|(f, _)| f.clone()).collect() };
        if tr.mode != Mode::Protected && !tr.files.is_empty() { names.push("Files".into()); }
        Ok(strings(vm, &names.iter().map(String::as_str).collect::<Vec<_>>()))
    }), None);
    accessor(vm, dt, "files", Some(|cx, t, _| {
        let id = transfer_id(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let tr = &h.sub.edit.clip.transfers[&id];
        let files = if !tr.mode.readable() { &[][..] } else { &tr.files[..] };
        Ok(JsValue::from_obj(crate::blob_js::file_list(vm, h, files)))
    }), None);
    accessor(vm, dt, "dropEffect", Some(|cx, t, _| effect(cx, t, None, true)), Some(|cx, t, a| effect(cx, t, Some(arg(a, 0)), true)));
    accessor(vm, dt, "effectAllowed", Some(|cx, t, _| effect(cx, t, None, false)), Some(|cx, t, a| effect(cx, t, Some(arg(a, 0)), false)));
    accessor(vm, dt, "items", Some(|cx, t, _| {
        let id = transfer_id(cx, t)?;
        let (vm, h) = host_parts(cx)?;
        let k = classes(h);
        let list = alloc(vm, h, k.list, "DataTransferItemList", id, vec![t]);
        let tr = &h.sub.edit.clip.transfers[&id];
        let names: Vec<String> = if tr.mode == Mode::Protected { Vec::new() } else { tr.data.iter().map(|(f, _)| f.clone()).collect() };
        let files = if !tr.mode.readable() { Vec::new() } else { tr.files.clone() };
        let obj = list.as_obj().unwrap();
        field(vm, obj, "length", JsValue::number((names.len() + files.len()) as f64));
        for (i, file) in files.into_iter().map(JsValue::from_obj).enumerate() {
            let ty = vm.new_string(&crate::blob_js::as_file(vm, h, file).map_or(String::new(), |(_, data)| data.mime));
            let item = alloc(vm, h, k.item, "DataTransferItem", id, vec![t, ty, file]);
            let kind = vm.new_string("file");
            field(vm, item.as_obj().unwrap(), "kind", kind);
            field(vm, item.as_obj().unwrap(), "type", ty);
            field(vm, obj, &(names.len() + i).to_string(), item);
        }
        for (i, name) in names.iter().enumerate() {
            let ty = vm.new_string(name);
            let item = alloc(vm, h, k.item, "DataTransferItem", id, vec![t, ty]);
            let kind = vm.new_string("string");
            field(vm, item.as_obj().unwrap(), "kind", kind);
            field(vm, item.as_obj().unwrap(), "type", ty);
            field(vm, obj, &i.to_string(), item);
        }
        Ok(list)
    }), None);
    let list = nonconstructible(vm, h, "DataTransferItemList", "");
    method(vm, list, "add", 1, |cx, t, a| {
        let dt = with_host(cx, |vm, h| { dyn_id(vm, t, classes(h).list).ok_or_else(|| vm.type_error("Illegal invocation"))?; Ok(internal(vm, t, 0)) })?;
        let id = transfer_id(cx, dt)?;
        let added = with_host(cx, |vm, h| {
            let Some((file, _)) = crate::blob_js::as_file(vm, h, arg(a, 0)).filter(|_| a.len() < 2) else { return Ok(false) };
            let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
            if tr.mode == Mode::ReadWrite { tr.files.push(file); }
            Ok(true)
        })?;
        if added {
            let items = crate::js_host::prop(cx, dt, "items")?;
            let last = crate::js_host::prop(cx, items, "length")?.as_number().unwrap_or(0.) as usize;
            return if last == 0 { Ok(JsValue::NULL) } else { cx.get_index(items, last - 1) };
        }
        let set_data = crate::js_host::prop(cx, dt, "setData")?;
        cx.call(set_data, dt, &[arg(a, 1), arg(a, 0)])?;
        Ok(JsValue::NULL)
    });
    for name in ["remove", "clear"] {
        method(vm, list, name, 0, |cx, t, a| {
            let dt = with_host(cx, |vm, h| { dyn_id(vm, t, classes(h).list).ok_or_else(|| vm.type_error("Illegal invocation"))?; Ok(internal(vm, t, 0)) })?;
            let index = if a.is_empty() { None } else { Some(cx.to_uint32(arg(a, 0))? as usize) };
            let id = transfer_id(cx, dt)?;
            let (_, h) = host_parts(cx)?;
            let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
            if tr.mode == Mode::ReadWrite {
                let texts = tr.data.len();
                match index {
                    Some(i) if i < texts => { tr.data.remove(i); }
                    Some(i) if i - texts < tr.files.len() => { tr.files.remove(i - texts); }
                    Some(_) => {}
                    None => { tr.data.clear(); tr.files.clear(); }
                }
            }
            Ok(JsValue::UNDEFINED)
        });
    }
    let item = nonconstructible(vm, h, "DataTransferItem", "");
    method(vm, item, "getAsFile", 0, |cx, t, _| with_host(cx, |vm, h| {
        let id = dyn_id(vm, t, classes(h).item).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        Ok(if h.sub.edit.clip.transfers[&id].mode.readable() && internal(vm, t, 2).is_object() { internal(vm, t, 2) } else { JsValue::NULL })
    }));
    method(vm, item, "getAsString", 1, |cx, t, a| {
        let cb = arg(a, 0);
        if !cb.is_object() { return Ok(JsValue::UNDEFINED); }
        let (dt, ty, file) = with_host(cx, |vm, h| { dyn_id(vm, t, classes(h).item).ok_or_else(|| vm.type_error("Illegal invocation"))?; Ok((internal(vm, t, 0), internal(vm, t, 1), internal(vm, t, 2))) })?;
        if file.is_object() { return Ok(JsValue::UNDEFINED); }
        let get = crate::js_host::prop(cx, dt, "getData")?;
        let id = transfer_id(cx, dt)?;
        if with_host(cx, |_, h| Ok(!h.sub.edit.clip.transfers[&id].mode.readable()))? { return Ok(JsValue::UNDEFINED); }
        let data = cx.call(get, dt, &[ty])?;
        let promise = Capability::from_result(cx, Ok(data))?;
        let then = crate::js_host::prop(cx, promise, "then")?;
        cx.call(then, promise, &[cb])?;
        Ok(JsValue::UNDEFINED)
    });
}
