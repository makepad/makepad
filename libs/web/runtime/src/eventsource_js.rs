#![forbid(unsafe_code)]
//! Server-sent events. Fetch owns the connection, redirect policy and cancellation.
//! A reader holds one pull at a time. Only the unfinished event spans pulls.
use crate::events_js::{self, LiveEvent};
use crate::fetch_js::{event_source_fetch, response_get, Capability};
use crate::frames::FrameTask;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, host_parts, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, new_proto};
use crate::streams_js::{acquire_reader, read_stream, ReadRequest};
use crate::transform_stream_js::{bound, react};
use makepad_js::error::JsResult;
use makepad_js::object::SlotValue;
use makepad_js::vm::Vm;
use makepad_js::{Atom, JsContext, JsValue, PropFlags};
use makepad_web_net::{MimeType, Url};

const CONNECTING: JsValue = JsValue::from_i32(0);
const OPEN: JsValue = JsValue::from_i32(1);
const CLOSED: JsValue = JsValue::from_i32(2);

// The EventTarget's traced slots. The intrinsic prototype brands the target
// independently of the prototype chosen by a subclass.
const BRAND: usize = 0;
const URL: usize = 1;
const CREDENTIALS: usize = 2;
const STATE: usize = 3;
const SIGNAL: usize = 4;
const LAST_ID: usize = 5;
const RETRY: usize = 6;
const TIMER: usize = 7;

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let proto = define_interface(vm, h, "EventSource", "EventTarget", construct);
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    vm.define_value(ctor, Atom::LENGTH, JsValue::from_i32(1), PropFlags(PropFlags::CONFIGURABLE));
    for (name, value) in [("CONNECTING", CONNECTING), ("OPEN", OPEN), ("CLOSED", CLOSED)] {
        let key = vm.atoms.intern(name);
        for obj in [proto, ctor] { vm.define_value(obj, key, value, PropFlags(PropFlags::ENUMERABLE)); }
    }
    accessor(vm, proto, "url", Some(|cx, t, _| get(cx, t, URL)), None);
    accessor(vm, proto, "withCredentials", Some(|cx, t, _| get(cx, t, CREDENTIALS)), None);
    accessor(vm, proto, "readyState", Some(|cx, t, _| get(cx, t, STATE)), None);
    events_js::event_handlers!(vm, proto, |cx: &mut JsContext, t, kind, set| {
        get(cx, t, BRAND)?;
        events_js::idl(cx, t, kind, set)
    }; "open", "error", "message");
    method(vm, proto, "close", 0, close);
}

fn get(cx: &mut JsContext, t: JsValue, slot: usize) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::EventTargetObj)?;
    let brand = internal(vm, t, BRAND).as_obj();
    if !brand.is_some_and(|o| h.is_proto_any_realm("EventSource", o)) {
        return Err(vm.type_error("Illegal EventSource receiver"));
    }
    // A parent may keep the wrapper after navigation retired its reader.
    if slot == STATE && h.events.target_owner_frame.get(&id).is_some_and(|&doc|
        !h.is_active_doc(doc) || h.try_proto_for_realm(h.doc_realm_id(doc), "EventSource") != brand) {
        return Ok(CLOSED);
    }
    Ok(internal(vm, t, slot))
}

fn set(vm: &mut Vm, t: JsValue, slot: usize, value: JsValue) {
    vm.host_internal_mut(t.as_obj().unwrap()).unwrap()[slot] = value;
}

fn owner(vm: &Vm, h: &WebHost) -> FrameTask {
    crate::frame_proxy::current_frame_realm(vm, h)
        .map_or_else(|| FrameTask::root(h), |r| FrameTask::in_realm(h, r))
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let proto = new_proto(cx, "EventSource")?;
    cx.root(JsValue::from_obj(proto));
    if a.is_empty() { return Err(cx.vm.type_error("EventSource requires a URL")); }
    let raw = cx.to_string(a[0])?;
    let init = arg(a, 1);
    let credentials = if init.is_nullish() {
        false
    } else {
        if !init.is_object() { return Err(cx.vm.type_error("Expected EventSourceInit")); }
        let value = prop(cx, init, "withCredentials")?;
        cx.vm.truthy(value)
    };
    let source = with_host(cx, |vm, h| {
        let task = owner(vm, h);
        let doc = task.doc.unwrap_or(h.page.doc);
        let url = Url::parse_with_base(&raw, &h.document_base(doc))
            .map_err(|_| h.dom_exception(vm, "SyntaxError", "Invalid EventSource URL"))?;
        if matches!(url.scheme(), "http" | "https") && Url::contains_dangling_markup(&raw) {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid EventSource URL"));
        }
        let url = vm.new_string(&url.to_string());
        let brand = JsValue::from_obj(h.proto(vm, "EventSource"));
        let signal = crate::abort_js::dependent_signal(vm, h, JsValue::UNDEFINED);
        let id = h.fresh_id();
        h.host_event_targets.insert(id, Vec::new());
        if task.frame.is_some() { h.events.target_owner_frame.insert(id, doc); }
        let slots = vec![brand, url, JsValue::from_bool(credentials), CONNECTING, signal,
            vm.new_string(""), JsValue::from_i32(3000), JsValue::NULL];
        Ok(h.alloc_with_proto(vm, HostClass::EventTargetObj, proto, id, slots))
    })?;
    cx.root(source);
    connect(cx, source)?;
    Ok(source)
}

fn connect(cx: &mut JsContext, t: JsValue) -> JsResult<()> {
    if get(cx, t, STATE)? != CONNECTING { return Ok(()); }
    if !with_host(cx, |vm, h| Ok(h.frame_task_live(owner(vm, h))))? {
        set(cx.vm, t, STATE, CLOSED);
        return Ok(());
    }
    let url = internal(cx.vm, t, URL);
    let credentials = if internal(cx.vm, t, CREDENTIALS) == JsValue::TRUE { "include" } else { "same-origin" };
    // Headers are ByteStrings. Last-Event-ID is the UTF-8 byte sequence of the ID.
    let id = internal(cx.vm, t, LAST_ID);
    let last = cx.to_string(id)?.trim_matches([' ', '\t']).bytes().map(char::from).collect();
    let options = cx.vm.alloc_ordinary(None);
    let headers = cx.vm.alloc_ordinary(None);
    let accept = cx.vm.new_string("text/event-stream");
    field(cx.vm, headers, "Accept", accept);
    field(cx.vm, options, "headers", JsValue::from_obj(headers));
    let signal = internal(cx.vm, t, SIGNAL);
    field(cx.vm, options, "signal", signal);
    for (name, value) in [("credentials", credentials), ("mode", "cors"), ("cache", "no-store")] {
        let value = cx.vm.new_string(value);
        field(cx.vm, options, name, value);
    }
    let options = cx.root(JsValue::from_obj(options));
    let pending = event_source_fetch(cx, &[url, options], last)?;
    react(cx, pending, received, failed, &[t])?;
    Ok(())
}

fn received(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, response) = (a[0], a[1]);
    if get(cx, t, STATE)? == CLOSED { return Ok(JsValue::UNDEFINED); }
    let status = response_get(cx, response, "status")?;
    let headers = response_get(cx, response, "headers")?;
    let valid = with_host(cx, |vm, h| {
        let hid = h.receiver_id(vm, headers, HostClass::Headers)?;
        Ok(status.as_number() == Some(200.) && MimeType::extract_from_headers(h.host_headers[&hid].list())
            .is_some_and(|mime| mime.essence() == "text/event-stream"))
    })?;
    if !valid { return disconnected(cx, t, false); }
    let url = response_get(cx, response, "url")?;
    let origin = Url::parse(&cx.to_string(url)?).map_or_else(|_| "null".into(), |u| u.origin().to_string());
    let stream = response_get(cx, response, "body")?;
    cx.root(stream);
    acquire_reader(cx, stream, false)?;
    with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, stream, HostClass::ReadableStream)?;
        let parser = Parser::new(owner(vm, h), origin);
        h.host_streams.get_mut(&sid).unwrap().event_source = Some(Box::new(parser));
        Ok(())
    })?;
    set(cx.vm, t, STATE, OPEN);
    fire(cx, t, "open", None)?;
    pull(cx, t, stream)
}

fn pull(cx: &mut JsContext, t: JsValue, stream: JsValue) -> JsResult<JsValue> {
    if internal(cx.vm, t, STATE) != OPEN { return Ok(JsValue::UNDEFINED); }
    let sid = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, stream, HostClass::ReadableStream)?;
        Ok(h.host_streams[&id].event_source.as_ref().filter(|p| h.frame_task_live(p.owner)).map(|_| id))
    })?;
    let Some(sid) = sid else { return close(cx, t, &[]) };
    let cap = Capability::new(cx)?;
    react(cx, cap.value(), chunk, failed, &[t, stream])?;
    read_stream(cx, sid, ReadRequest::Promise(cap))?;
    Ok(JsValue::UNDEFINED)
}

fn chunk(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let (t, stream) = (a[0], a[1]);
    if internal(cx.vm, t, STATE) != OPEN { return Ok(JsValue::UNDEFINED); }
    let Some(result) = a[2].as_obj() else { return disconnected(cx, t, false) };
    if own(cx.vm, result, "done") == JsValue::TRUE { return disconnected(cx, t, true); }
    let data = own(cx.vm, result, "value");
    let (sid, parser) = with_host(cx, |vm, h| {
        let sid = h.receiver_id(vm, stream, HostClass::ReadableStream)?;
        Ok((sid, h.host_streams.get_mut(&sid).unwrap().event_source.take()))
    })?;
    let Some(mut parser) = parser else { return close(cx, t, &[]) };
    let mut consumed = 0;
    while let Some(bytes) = cx.vm.as_bytes_view(data).and_then(|b| b.get(consumed..)).filter(|b| !b.is_empty()) {
        let (used, event) = parser.feed(bytes);
        consumed += used;
        cx.vm.check_alloc(parser.buffered())?;
        if let Some(retry) = parser.retry.take() { set(cx.vm, t, RETRY, JsValue::number(f64::from(retry))); }
        if let Some(id) = parser.committed_id.take() {
            cx.vm.check_string_len(id.len())?;
            let value = cx.vm.new_string(&id);
            set(cx.vm, t, LAST_ID, value);
        }
        if let Some((kind, text)) = event {
            if !with_host(cx, |_, h| Ok(h.frame_task_live(parser.owner)))? { return close(cx, t, &[]); }
            cx.vm.tick()?;
            fire(cx, t, &kind, Some((&text, &parser.origin)))?;
            if internal(cx.vm, t, STATE) != OPEN { return Ok(JsValue::UNDEFINED); }
        }
    }
    with_host(cx, |_, h| {
        if let Some(s) = h.host_streams.get_mut(&sid) { s.event_source = Some(parser); }
        Ok(())
    })?;
    pull(cx, t, stream)
}

fn fire(cx: &mut JsContext, t: JsValue, kind: &str, message: Option<(&str, &str)>) -> JsResult<()> {
    let event = with_host(cx, |vm, h| {
        let class = if message.is_some() { "MessageEvent" } else { "Event" };
        vm.check_string_len(kind.len())?;
        let (_, ev) = h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::NULL));
        if let Some((text, origin)) = message {
            vm.check_string_len(text.len())?;
            let obj = ev.as_obj().unwrap();
            let text = vm.new_string(text);
            let origin = vm.new_string(origin);
            let last = internal(vm, t, LAST_ID);
            let ports = JsValue::from_obj(vm.new_array(vec![]));
            for (key, value) in [("data", text), ("origin", origin), ("lastEventId", last),
                ("source", JsValue::NULL), ("ports", ports)] {
                field(vm, obj, key, value);
            }
        }
        Ok(ev)
    })?;
    events_js::dispatch(cx, t, event).map(|_| ())
}

fn failed(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    // Policy denials are permanent. Network failures and a lost live stream reconnect.
    let reason = a.last().copied().unwrap_or(JsValue::UNDEFINED);
    let denied = with_host(cx, |vm, h| Ok(reason.as_obj().and_then(|obj| vm.object_proto(obj))
        .is_some_and(|proto| h.is_dom_exception_proto(proto))))?;
    disconnected(cx, a[0], !denied)
}

// Use the host's timers even if the page has replaced its timeout functions.
// The receiving Window binds the timer to the document and realm incarnation.
fn timer(cx: &mut JsContext, name: &str, args: &[JsValue]) -> JsResult<JsValue> {
    let (native, window) = with_host(cx, |vm, h| {
        let key = vm.atoms.intern(name);
        let intrinsic = h.frames.pristine_root_props.iter().find_map(|&(k, slot, _)| match slot {
            SlotValue::Data(f) if k == key => f.as_obj(),
            _ => None,
        }).ok_or_else(|| vm.type_error("Timer unavailable"))?;
        let f = vm.clone_native_fn_in_current_realm(intrinsic).ok_or_else(|| vm.type_error("Timer unavailable"))?;
        Ok((JsValue::from_obj(f), JsValue::from_obj(crate::window_attributes::realm_window(vm, h))))
    })?;
    cx.root(native);
    cx.call(native, window, args)
}

fn disconnected(cx: &mut JsContext, t: JsValue, retry: bool) -> JsResult<JsValue> {
    if get(cx, t, STATE)? == CLOSED { return Ok(JsValue::UNDEFINED); }
    if retry {
        set(cx.vm, t, STATE, CONNECTING);
    } else {
        close(cx, t, &[])?;
    }
    fire(cx, t, "error", None)?;
    if internal(cx.vm, t, STATE) == CONNECTING {
        let reconnect = bound(cx, |cx, _, a| {
            set(cx.vm, a[0], TIMER, JsValue::NULL);
            connect(cx, a[0])?;
            Ok(JsValue::UNDEFINED)
        }, &[t]);
        let delay = internal(cx.vm, t, RETRY);
        let id = timer(cx, "setTimeout", &[reconnect, delay])?;
        set(cx.vm, t, TIMER, id);
    }
    Ok(JsValue::UNDEFINED)
}

fn close(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    if get(cx, t, STATE)? == CLOSED { return Ok(JsValue::UNDEFINED); }
    set(cx.vm, t, STATE, CLOSED);
    let id = internal(cx.vm, t, TIMER);
    if !id.is_null() {
        set(cx.vm, t, TIMER, JsValue::NULL);
        timer(cx, "clearTimeout", &[id])?;
    }
    let signal = internal(cx.vm, t, SIGNAL);
    let (sig_id, reason) = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, signal, HostClass::AbortSignal)?;
        let error = h.dom_exception(vm, "AbortError", "EventSource closed");
        Ok((id, crate::transform_stream_js::thrown(error)?))
    })?;
    crate::abort_js::trigger_abort(cx, sig_id, signal, reason)?;
    Ok(JsValue::UNDEFINED)
}

/// CR and LF never occur inside a UTF-8 code point. Decode each complete
/// line once, even when either a code point or CRLF spans network chunks.
pub(crate) struct Parser {
    owner: FrameTask,
    origin: String,
    first: bool,
    after_cr: bool,
    line: Vec<u8>,
    data: String,
    kind: String,
    pending_id: Option<String>,
    committed_id: Option<String>,
    retry: Option<u32>,
}

impl Parser {
    fn new(owner: FrameTask, origin: String) -> Self {
        Self {
            owner, origin, first: true, after_cr: false, line: Vec::new(),
            data: String::new(), kind: String::new(), pending_id: None, committed_id: None, retry: None,
        }
    }

    fn buffered(&self) -> usize {
        self.line.capacity() + self.data.capacity() + self.kind.capacity()
            + self.pending_id.as_ref().map_or(0, String::capacity)
            + self.committed_id.as_ref().map_or(0, String::capacity)
    }

    /// Stop at each dispatch so close() and frame teardown take effect before
    /// another event in this very chunk can run.
    fn feed(&mut self, bytes: &[u8]) -> (usize, Option<(String, String)>) {
        for (i, &b) in bytes.iter().enumerate() {
            if std::mem::take(&mut self.after_cr) && b == b'\n' { continue; }
            if !matches!(b, b'\r' | b'\n') { self.line.push(b); continue; }
            self.after_cr = b == b'\r';
            let raw = if std::mem::take(&mut self.first) {
                self.line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&self.line)
            } else { &self.line };
            let line = String::from_utf8_lossy(raw);
            if line.is_empty() {
                if self.pending_id.is_some() { self.committed_id = self.pending_id.take(); }
                let mut kind = std::mem::take(&mut self.kind);
                self.line.clear();
                if self.data.pop().is_some() {
                    if kind.is_empty() { kind.push_str("message"); }
                    return (i + 1, Some((kind, std::mem::take(&mut self.data))));
                }
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((&line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "data" => { self.data.push_str(value); self.data.push('\n'); }
                "event" => self.kind = value.into(),
                "id" if !value.contains('\0') => self.pending_id = Some(value.into()),
                "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                    self.retry = Some(value.parse().unwrap_or(u32::MAX));
                }
                _ => {}
            }
            self.line.clear();
        }
        (bytes.len(), None)
    }
}
