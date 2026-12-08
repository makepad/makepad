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
use crate::js_host::{accessor, arg, field, internal, method, own, with_host, WebHost};
use crate::ranges::LiveRange;
use crate::session::{Events, PageSession};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsValue, NativeCallback, ObjId, ObjectKind, PropFlags};
use makepad_web_dom::{Dom, NodeId};
use makepad_web_types::{ClipboardPayload, ClipboardReadPolicy};
use std::collections::HashMap;

/// How long a user gesture lets a page use `navigator.clipboard`.
const ACTIVATION_MS: f64 = 5000.0;
const TYPES: [&str; 3] = ["text/plain", "text/html", "image/png"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode { ReadWrite, ReadOnly, Protected }

pub(crate) struct Transfer {
    mode: Mode,
    data: Vec<(String, String)>,
    drop_effect: String,
    effect_allowed: String,
}

#[derive(Clone, Copy)]
struct Classes { transfer: HostClassId, list: HostClassId, item: HostClassId, clip_item: HostClassId }

struct PendingRead { id: u64, cap: Capability, items: bool }

#[derive(Default)]
pub(crate) struct ClipboardState {
    classes: Option<Classes>,
    transfers: HashMap<u64, Transfer>,
    /// A `ClipboardItem`'s flavours: type and bytes.
    items: HashMap<u64, Vec<(String, Vec<u8>)>>,
    reads: Vec<PendingRead>,
}

impl ClipboardState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool {
        self.classes.is_some_and(|k| [k.transfer, k.list, k.item, k.clip_item].contains(&c))
    }
    pub(crate) fn mark_roots(&mut self, tr: &mut GcTracer<'_>) {
        for r in &self.reads { r.cap.trace(tr); }
    }
    pub(crate) fn finalize_object(&mut self, class: HostClassId, id: u64) {
        let Some(k) = self.classes else { return };
        if class == k.transfer { self.transfers.remove(&id); }
        if class == k.clip_item { self.items.remove(&id); }
    }
    pub(crate) fn shutdown(&mut self) { self.reads.clear(); }
    pub(crate) fn has_pending_reads(&self) -> bool { !self.reads.is_empty() }
}

fn classes(h: &WebHost) -> Classes { h.sub.edit.clip.classes.expect("clipboard classes installed") }
fn dyn_id(vm: &Vm, v: JsValue, class: HostClassId) -> Option<u64> {
    match &vm.heap.obj(v.as_obj()?).kind {
        ObjectKind::Host { class_id, data_id, .. } if *class_id == class => Some(*data_id),
        _ => None,
    }
}
fn alloc(vm: &mut Vm, h: &WebHost, class: HostClassId, proto: &str, id: u64, internal: Vec<JsValue>) -> JsValue {
    JsValue::from_obj(vm.alloc_object(Some(h.protos[proto]), ObjectKind::Host { class_id: class, data_id: id, internal }))
}
fn strings(vm: &mut Vm, list: &[&str]) -> JsValue {
    let values = list.iter().map(|s| vm.new_string(s)).collect();
    JsValue::from_obj(vm.new_array(values))
}
fn illegal(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> { Err(cx.vm.type_error("Illegal constructor")) }

/// An interface object on the global: its prototype under `parent`'s, and its constructor.
fn interface(vm: &mut Vm, h: &mut WebHost, name: &'static str, parent: &str, ctor: NativeCallback) -> ObjId {
    let base = h.protos.get(parent).copied().unwrap_or(vm.realm.object_proto);
    let proto = vm.alloc_object(Some(base), ObjectKind::Ordinary);
    h.protos.insert(name, proto);
    let f = vm.new_native_fn(name, 0, ctor, true);
    vm.define_value(f, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    if let Some(&pp) = h.protos.get(parent) {
        let parent_ctor = own(vm, pp, "constructor").as_obj();
        vm.set_object_proto(f, parent_ctor);
    }
    let tag = vm.new_string(name);
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(f), PropFlags::HIDDEN);
    let key = vm.atoms.intern(name);
    let global = vm.global;
    vm.define_value(global, key, JsValue::from_obj(f), PropFlags::HIDDEN);
    proto
}

fn format_key(f: &str) -> String {
    match f.trim().to_ascii_lowercase().as_str() { "text" => "text/plain".into(), "url" => "text/uri-list".into(), other => other.into() }
}

/// A new `DataTransfer` over `data`.
fn new_transfer(vm: &mut Vm, h: &mut WebHost, mode: Mode, data: Vec<(String, String)>) -> (JsValue, u64) {
    let id = h.fresh_id();
    h.sub.edit.clip.transfers.insert(id, Transfer { mode, data, drop_effect: "none".into(), effect_allowed: "uninitialized".into() });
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
fn transfer_payload(t: &Transfer) -> ClipboardPayload {
    let get = |k: &str| t.data.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
    ClipboardPayload { text: get("text/plain"), html: get("text/html"), png: None }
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

fn write_host(vm: &mut Vm, h: &mut WebHost, payload: ClipboardPayload) -> JsResult<()> {
    let Some(host) = h.config.clipboard_host.clone() else {
        return Err(h.dom_exception(vm, "NotAllowedError", "There is no clipboard"));
    };
    let origin = h.page.origin.to_string();
    host.write(&origin, payload).map_err(|e| h.dom_exception(vm, "DataError", &e))
}

/// Fires `copy`, `cut` or `paste` (with `paste`'s payload) and does what it asks. A paste into a
/// text field is handed back as text.
pub(crate) fn clipboard_event(cx: &mut JsContext, kind: &str, paste: Option<ClipboardPayload>) -> JsResult<Option<String>> {
    let (target, event, id) = with_host(cx, |vm, h| {
        let data = match &paste { Some(p) => payload_data(vm, h, p)?, None => Vec::new() };
        let (dt, id) = new_transfer(vm, h, if paste.is_some() { Mode::ReadOnly } else { Mode::ReadWrite }, data);
        let (_, ev) = h.new_event(vm, "ClipboardEvent", crate::events_js::LiveEvent::new(kind, true, true, JsValue::NULL));
        field(vm, ev.as_obj().unwrap(), "clipboardData", dt);
        let dom = &h.page.dom;
        let target = h.input.focus.or_else(|| editable::selected(h).map(|(_, r)| r.start.node)
            .map(|n| if dom.element_data(n).is_some() { n } else { dom.parent(n).unwrap_or(n) }))
            .unwrap_or(h.page.doc);
        Ok((h.wrap_node(vm, target), ev, id))
    })?;
    let mark = cx.root_mark();
    cx.root(target);
    cx.root(event);
    let allowed = crate::events_js::dispatch(cx, target, event);
    cx.root_reset(mark);
    let allowed = allowed?;
    let data = with_host(cx, |_, h| {
        let t = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
        t.mode = Mode::Protected;
        Ok((!allowed).then(|| transfer_payload(t)))
    })?;
    if kind != "paste" {
        let cut_host = with_host(cx, |vm, h| {
            let payload = match data { Some(p) => Some(p), None => selection_payload(h) };
            if let Some(p) = payload.filter(|p| !p.is_empty()) { write_host(vm, h, p).ok(); }
            let host = editable::selected(h).filter(|(_, r)| r.start != r.end)
                .and_then(|(_, r)| editable::editing_host(h, r.start.node).filter(|(x, _)| h.page.dom.contains(*x, r.end.node)));
            Ok((focused_field(h), host))
        })?;
        if allowed && kind == "cut" {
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
        h.sub.edit.design_mode.then(|| editable::document_element(&h.page.dom, h.page.doc)).flatten().and_then(|d| editable::editing_host(h, d))
    })))?;
    let Some((host, mode)) = focus else { return Ok(payload.text) };
    let (transfer, data) = with_host(cx, |vm, h| {
        let data = payload_data(vm, h, &payload)?;
        Ok((new_transfer(vm, h, Mode::ReadOnly, data.clone()).0, data))
    })?;
    let html = data.iter().find(|(f, _)| f == "text/html").map(|(_, v)| v.as_str()).filter(|_| mode == EditableMode::True);
    let text = payload.text.as_deref().unwrap_or("");
    let op = match html { Some(markup) => EditOp::Html(markup), None => EditOp::Text(text) };
    let init = InputInit { transfer, ..InputInit::new("insertFromPaste", html.is_none().then_some(text)) };
    cx.root(transfer);
    editable::user_edit(cx, host, op, &init)?;
    Ok(None)
}

impl PageSession {
    /// The user's copy, cut or paste.
    pub(crate) fn clipboard_input(&mut self, kind: &str, paste: Option<ClipboardPayload>, events: &mut Events) {
        let typed = self.run_edit(events, |cx| clipboard_event(cx, kind, paste)).flatten();
        if let Some(text) = typed.filter(|t| !t.is_empty()) {
            self.insert_control_text(&text, "insertFromPaste", events);
        }
    }

    /// Settles the `navigator.clipboard` reads the host has answered.
    pub(crate) fn step_edit(&mut self, events: &mut Events) {
        if self.host.sub.edit.clip.reads.is_empty() { return; }
        let Some(host) = self.host.config.clipboard_host.clone() else { return };
        let mut ready = Vec::new();
        self.host.sub.edit.clip.reads.retain(|r| match host.poll_read(r.id) {
            Some(answer) => { ready.push((r.cap, r.items, answer)); false }
            None => true,
        });
        if ready.is_empty() { return; }
        self.run_edit(events, |cx| {
            for (cap, _, _) in &ready { cap.root(cx); }
            for (cap, items, answer) in ready {
                let value = with_host(cx, |vm, h| match answer {
                    Err(e) => Err(h.dom_exception(vm, "NotAllowedError", &e)),
                    Ok(p) if items => {
                        let mut flavours = Vec::new();
                        if let Some(t) = p.text { flavours.push(("text/plain".to_string(), t.into_bytes())); }
                        if let Some(m) = p.html { flavours.push(("text/html".to_string(), crate::editable_cmd::sanitize_html(vm, h, &m)?.into_bytes())); }
                        if let Some(png) = p.png { flavours.push(("image/png".to_string(), png)); }
                        let id = h.fresh_id();
                        h.sub.edit.clip.items.insert(id, flavours);
                        let item = alloc(vm, h, classes(h).clip_item, "ClipboardItem", id, vec![]);
                        Ok(JsValue::from_obj(vm.new_array(vec![item])))
                    }
                    Ok(p) => Ok(vm.new_string(p.text.as_deref().unwrap_or(""))),
                });
                cap.settle(cx, value)?;
            }
            Ok(())
        });
    }
}

/// Copies or cuts through `document.execCommand`, which needs transient user activation.
pub(crate) fn exec_clipboard(cx: &mut JsContext, kind: &str) -> JsResult<bool> {
    let active = with_host(cx, |_, h| Ok(h.clock.now() - h.sub.edit.st.last_user_activation_ms <= ACTIVATION_MS))?;
    if !active { return Ok(false); }
    clipboard_event(cx, kind, None)?;
    Ok(true)
}

// ----- navigator.clipboard -----

/// Whether the page may use the clipboard now (`read`: and read it).
fn gate(vm: &mut Vm, h: &mut WebHost, read: bool) -> JsResult<()> {
    if h.clock.now() - h.sub.edit.st.last_user_activation_ms > ACTIVATION_MS {
        return Err(h.dom_exception(vm, "NotAllowedError", "Clipboard access needs a user gesture"));
    }
    if read && h.config.clipboard_read_policy == ClipboardReadPolicy::DenyAll {
        return Err(h.dom_exception(vm, "NotAllowedError", "Reading the clipboard is not allowed"));
    }
    Ok(())
}

fn clipboard_write(cx: &mut JsContext, payload: JsResult<ClipboardPayload>) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = payload.and_then(|p| with_host(cx, |vm, h| { gate(vm, h, false)?; write_host(vm, h, p)?; Ok(JsValue::UNDEFINED) }));
    cap.settle(cx, result)
}

fn clipboard_read(cx: &mut JsContext, items: bool) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    let result = with_host(cx, |vm, h| {
        gate(vm, h, true)?;
        let Some(host) = h.config.clipboard_host.clone() else {
            return Err(h.dom_exception(vm, "NotAllowedError", "There is no clipboard"));
        };
        let id = h.fresh_id();
        host.request_read(&h.page.origin.to_string(), id).map_err(|e| h.dom_exception(vm, "NotAllowedError", &e))?;
        h.sub.edit.clip.reads.push(PendingRead { id, cap, items });
        Ok(())
    });
    match result { Ok(()) => Ok(JsValue::from_obj(cap.promise())), Err(e) => cap.settle(cx, Err(e)) }
}

/// A `ClipboardItem` value: a string or a `Blob`.
fn item_bytes(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<u8>> {
    let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, v, crate::js_host::HostClass::Blob).and_then(|id| h.host_blobs.get(&id))
        .map(|b| b.bytes[b.offset..b.offset + b.len].to_vec())))?;
    if let Some(bytes) = blob { return Ok(bytes); }
    if v.is_object() && !crate::js_host::prop(cx, v, "then")?.is_undefined() {
        return Err(cx.vm.type_error("ClipboardItem takes strings and Blobs"));
    }
    Ok(cx.to_string(v)?.as_bytes().to_vec())
}

fn payload_of_items(cx: &mut JsContext, list: JsValue) -> JsResult<ClipboardPayload> {
    let first = if list.is_object() { crate::js_host::prop(cx, list, "0")? } else { JsValue::UNDEFINED };
    with_host(cx, |vm, h| {
        let id = dyn_id(vm, first, classes(h).clip_item).ok_or_else(|| vm.type_error("write() takes ClipboardItems"))?;
        let flavours = h.sub.edit.clip.items.get(&id).cloned().unwrap_or_default();
        let get = |k: &str| flavours.iter().find(|(t, _)| t == k).map(|(_, b)| b.clone());
        Ok(ClipboardPayload {
            text: get("text/plain").map(|b| String::from_utf8_lossy(&b).into_owned()),
            html: get("text/html").map(|b| String::from_utf8_lossy(&b).into_owned()),
            png: get("image/png"),
        })
    })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let k = Classes {
        transfer: WebHost::register_dynamic_class(vm, "DataTransfer"),
        list: WebHost::register_dynamic_class(vm, "DataTransferItemList"),
        item: WebHost::register_dynamic_class(vm, "DataTransferItem"),
        clip_item: WebHost::register_dynamic_class(vm, "ClipboardItem"),
    };
    h.sub.edit.clip.classes = Some(k);
    interface(vm, h, "ClipboardEvent", "Event", |cx, _, a| {
        let ev = crate::events_js::construct_event(cx, a, "ClipboardEvent")?;
        let init = arg(a, 1);
        let data = if init.is_object() { crate::js_host::prop(cx, init, "clipboardData")? } else { JsValue::NULL };
        field(cx.vm, ev.as_obj().unwrap(), "clipboardData", if data.is_undefined() { JsValue::NULL } else { data });
        Ok(ev)
    });
    install_transfer(vm, h);
    let secure = own(vm, vm.global, "isSecureContext");
    if !vm.truthy(secure) { return; }
    let ci = interface(vm, h, "ClipboardItem", "", |cx, _, a| {
        let record = arg(a, 0);
        if !record.is_object() { return Err(cx.vm.type_error("ClipboardItem needs a record of types")); }
        let mut flavours = Vec::new();
        for atom in cx.mop_own_keys(record.as_obj().unwrap())? {
            if cx.vm.atoms.is_symbol(atom) { continue; }
            let key = cx.vm.atom_to_value(atom);
            let name = cx.to_string(key)?.to_ascii_lowercase();
            let v = cx.get_v(record, atom)?;
            let bytes = item_bytes(cx, v)?;
            flavours.push((name, bytes));
        }
        with_host(cx, |vm, h| {
            let id = h.fresh_id();
            h.sub.edit.clip.items.insert(id, flavours);
            Ok(alloc(vm, h, classes(h).clip_item, "ClipboardItem", id, vec![]))
        })
    });
    let supports = vm.new_native_fn("supports", 1, |cx, _, a| {
        let t = cx.to_string(arg(a, 0))?;
        Ok(JsValue::from_bool(TYPES.contains(&t.to_ascii_lowercase().as_str())))
    }, false);
    let ctor = own(vm, ci, "constructor").as_obj().unwrap();
    field(vm, ctor, "supports", JsValue::from_obj(supports));
    accessor(vm, ci, "types", Some(|cx, t, _| with_host(cx, |vm, h| {
        let id = dyn_id(vm, t, classes(h).clip_item).ok_or_else(|| vm.type_error("Illegal invocation"))?;
        let names: Vec<String> = h.sub.edit.clip.items.get(&id).map_or(Vec::new(), |f| f.iter().map(|(t, _)| t.clone()).collect());
        Ok(strings(vm, &names.iter().map(String::as_str).collect::<Vec<_>>()))
    })), None);
    accessor(vm, ci, "presentationStyle", Some(|cx, _, _| Ok(cx.vm.new_string("unspecified"))), None);
    method(vm, ci, "getType", 1, |cx, t, a| {
        let ty = cx.to_string(arg(a, 0))?.to_ascii_lowercase();
        let cap = Capability::new(cx)?;
        let blob = with_host(cx, |vm, h| {
            let id = dyn_id(vm, t, classes(h).clip_item).ok_or_else(|| vm.type_error("Illegal invocation"))?;
            let bytes = h.sub.edit.clip.items.get(&id).and_then(|f| f.iter().find(|(k, _)| *k == ty)).map(|(_, b)| b.clone());
            match bytes {
                Some(b) => Ok(crate::blob_js::alloc_blob(vm, h, crate::blob_js::BlobData::new(b, &ty))),
                None => Err(h.dom_exception(vm, "NotFoundError", "The item has no such type")),
            }
        });
        cap.settle(cx, blob)
    });
    let cp = interface(vm, h, "Clipboard", "EventTarget", illegal);
    method(vm, cp, "writeText", 1, |cx, _, a| {
        let text = cx.to_string(arg(a, 0)).map(|t| ClipboardPayload::text(t.to_string()));
        clipboard_write(cx, text)
    });
    method(vm, cp, "write", 1, |cx, _, a| { let p = payload_of_items(cx, arg(a, 0)); clipboard_write(cx, p) });
    method(vm, cp, "readText", 0, |cx, _, _| clipboard_read(cx, false));
    method(vm, cp, "read", 0, |cx, _, _| clipboard_read(cx, true));
    let clipboard = vm.alloc_object(Some(cp), ObjectKind::Ordinary);
    crate::navigator_js::navigator_getter(vm, h, "clipboard", JsValue::from_obj(clipboard));
}

/// `dropEffect` (`drop`) or `effectAllowed`: read, or set to `value`.
fn effect(cx: &mut JsContext, t: JsValue, value: Option<JsValue>, drop: bool) -> JsResult<JsValue> {
    let id = transfer_id(cx, t)?;
    let value = match value { Some(v) => Some(cx.to_string(v)?.to_string()), None => None };
    with_host(cx, |vm, h| {
        let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
        let slot = if drop { &mut tr.drop_effect } else { &mut tr.effect_allowed };
        match value { Some(v) => { *slot = v; Ok(JsValue::UNDEFINED) } None => Ok(vm.new_string(slot)) }
    })
}

fn install_transfer(vm: &mut Vm, h: &mut WebHost) {
    let dt = interface(vm, h, "DataTransfer", "", |cx, _, _| {
        if cx.vm.native_new_target.is_undefined() { return Err(cx.vm.type_error("DataTransfer requires new")); }
        with_host(cx, |vm, h| Ok(new_transfer(vm, h, Mode::ReadWrite, Vec::new()).0))
    });
    method(vm, dt, "getData", 1, |cx, t, a| {
        let id = transfer_id(cx, t)?;
        let key = format_key(&cx.to_string(arg(a, 0))?);
        with_host(cx, |vm, h| {
            let tr = &h.sub.edit.clip.transfers[&id];
            let v = if tr.mode == Mode::Protected { None } else { tr.data.iter().find(|(f, _)| *f == key).map(|(_, v)| v.clone()) };
            Ok(vm.new_string(v.as_deref().unwrap_or("")))
        })
    });
    method(vm, dt, "setData", 2, |cx, t, a| {
        let id = transfer_id(cx, t)?;
        let (key, value) = (format_key(&cx.to_string(arg(a, 0))?), cx.to_string(arg(a, 1))?.to_string());
        with_host(cx, |_, h| {
            let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
            if tr.mode == Mode::ReadWrite {
                tr.data.retain(|(f, _)| *f != key);
                tr.data.push((key, value));
            }
            Ok(JsValue::UNDEFINED)
        })
    });
    method(vm, dt, "clearData", 0, |cx, t, a| {
        let id = transfer_id(cx, t)?;
        let key = if arg(a, 0).is_undefined() { None } else { Some(format_key(&cx.to_string(arg(a, 0))?)) };
        with_host(cx, |_, h| {
            let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
            if tr.mode == Mode::ReadWrite { tr.data.retain(|(f, _)| key.as_ref().is_some_and(|k| k != f)); }
            Ok(JsValue::UNDEFINED)
        })
    });
    accessor(vm, dt, "types", Some(|cx, t, _| {
        let id = transfer_id(cx, t)?;
        with_host(cx, |vm, h| {
            let tr = &h.sub.edit.clip.transfers[&id];
            let names: Vec<String> = if tr.mode == Mode::Protected { Vec::new() } else { tr.data.iter().map(|(f, _)| f.clone()).collect() };
            Ok(strings(vm, &names.iter().map(String::as_str).collect::<Vec<_>>()))
        })
    }), None);
    accessor(vm, dt, "files", Some(|cx, _, _| Ok(JsValue::from_obj(cx.vm.new_array(Vec::new())))), None);
    accessor(vm, dt, "dropEffect", Some(|cx, t, _| effect(cx, t, None, true)), Some(|cx, t, a| effect(cx, t, Some(arg(a, 0)), true)));
    accessor(vm, dt, "effectAllowed", Some(|cx, t, _| effect(cx, t, None, false)), Some(|cx, t, a| effect(cx, t, Some(arg(a, 0)), false)));
    accessor(vm, dt, "items", Some(|cx, t, _| {
        let id = transfer_id(cx, t)?;
        with_host(cx, |vm, h| {
            let k = classes(h);
            let list = alloc(vm, h, k.list, "DataTransferItemList", id, vec![t]);
            let tr = &h.sub.edit.clip.transfers[&id];
            let names: Vec<String> = if tr.mode == Mode::Protected { Vec::new() } else { tr.data.iter().map(|(f, _)| f.clone()).collect() };
            let obj = list.as_obj().unwrap();
            field(vm, obj, "length", JsValue::number(names.len() as f64));
            for (i, name) in names.iter().enumerate() {
                let ty = vm.new_string(name);
                let item = alloc(vm, h, k.item, "DataTransferItem", id, vec![t, ty]);
                let kind = vm.new_string("string");
                field(vm, item.as_obj().unwrap(), "kind", kind);
                field(vm, item.as_obj().unwrap(), "type", ty);
                field(vm, obj, &i.to_string(), item);
            }
            Ok(list)
        })
    }), None);
    let list = interface(vm, h, "DataTransferItemList", "", illegal);
    method(vm, list, "add", 2, |cx, t, a| {
        let dt = with_host(cx, |vm, h| { dyn_id(vm, t, classes(h).list).ok_or_else(|| vm.type_error("Illegal invocation"))?; Ok(internal(vm, t, 0)) })?;
        let set_data = crate::js_host::prop(cx, dt, "setData")?;
        cx.call(set_data, dt, &[arg(a, 1), arg(a, 0)])?;
        Ok(JsValue::NULL)
    });
    for name in ["remove", "clear"] {
        method(vm, list, name, 0, |cx, t, a| {
            let dt = with_host(cx, |vm, h| { dyn_id(vm, t, classes(h).list).ok_or_else(|| vm.type_error("Illegal invocation"))?; Ok(internal(vm, t, 0)) })?;
            let index = if a.is_empty() { None } else { Some(cx.to_uint32(arg(a, 0))? as usize) };
            let id = transfer_id(cx, dt)?;
            with_host(cx, |_, h| {
                let tr = h.sub.edit.clip.transfers.get_mut(&id).unwrap();
                if tr.mode == Mode::ReadWrite {
                    match index { Some(i) if i < tr.data.len() => { tr.data.remove(i); } Some(_) => {} None => tr.data.clear() }
                }
                Ok(JsValue::UNDEFINED)
            })
        });
    }
    let item = interface(vm, h, "DataTransferItem", "", illegal);
    method(vm, item, "getAsFile", 0, |_, _, _| Ok(JsValue::NULL));
    method(vm, item, "getAsString", 1, |cx, t, a| {
        let cb = arg(a, 0);
        if !cb.is_object() { return Ok(JsValue::UNDEFINED); }
        let (dt, ty) = with_host(cx, |vm, h| { dyn_id(vm, t, classes(h).item).ok_or_else(|| vm.type_error("Illegal invocation"))?; Ok((internal(vm, t, 0), internal(vm, t, 1))) })?;
        let get = crate::js_host::prop(cx, dt, "getData")?;
        let id = transfer_id(cx, dt)?;
        if with_host(cx, |_, h| Ok(h.sub.edit.clip.transfers[&id].mode == Mode::Protected))? { return Ok(JsValue::UNDEFINED); }
        let data = cx.call(get, dt, &[ty])?;
        let cap = Capability::new(cx)?;
        let promise = cap.settle(cx, Ok(data))?;
        let then = crate::js_host::prop(cx, promise, "then")?;
        cx.call(then, promise, &[cb])?;
        Ok(JsValue::UNDEFINED)
    });
}
