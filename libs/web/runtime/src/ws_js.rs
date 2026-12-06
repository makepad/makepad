use crate::blob_js::{alloc_blob, BlobData};
use crate::events_js::LiveEvent;
use crate::fetch_js::{attach_abort_hook, parse_signal_opt, AbortHook};
use crate::js_host::{accessor, arg, field, method, own, prop, report_throw, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::{error::JsResult, vm::Vm};
use makepad_js::{Atom, GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_web_dom::EventPhase;
use makepad_web_net::{Host, SocketWsTransport, Url, WsConnection, WsEvent, WsHandshakeRequest, WsLimits, WsMessage};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub(crate) enum ReadyState {
    Connecting,
    Open,
    Closing,
    Closed,
}
struct Listener {
    id: u64,
    kind: String,
    callback: ObjId,
    once: bool,
    capture: bool,
    passive: bool,
    handler: bool,
}
pub(crate) struct JsWebSocket {
    pub obj: ObjId,
    url: String,
    http_url: Url,
    origin: String,
    ready_state: ReadyState,
    protocol: String,
    extensions: String,
    binary_type_arraybuffer: bool,
    conn: Option<WsConnection>,
    listeners: Vec<Listener>,
}
impl JsWebSocket {
    pub fn keep_alive(&self) -> bool {
        (self.ready_state != ReadyState::Closed && !self.listeners.is_empty())
            || self.conn.as_ref().is_some_and(|c| c.buffered_amount() > 0)
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for listener in &self.listeners {
            tr.mark_obj(listener.callback);
        }
    }
}
impl WebHost {
    pub fn abort_websockets(&mut self) {
        for ws in self.websockets.values_mut() {
            ws.conn.take();
            ws.ready_state = ReadyState::Closed;
        }
    }
}

pub(crate) fn constructor(name: &str) -> Option<NativeCallback> {
    (name == "WebSocket").then_some(construct as NativeCallback)
}
fn protocols(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<String>> {
    if v.is_undefined() {
        return Ok(vec![]);
    }
    if !v.is_object() {
        return Ok(vec![cx.to_string(v)?.to_string()]);
    }
    let method = cx.get_v(v, Atom::SYM_ITERATOR)?;
    let iter = cx.call(method, v, &[])?;
    cx.root(iter);
    let next = prop(cx, iter, "next")?;
    cx.root(next);
    let mut values = Vec::new();
    loop {
        cx.vm.tick()?;
        let mark = cx.root_mark();
        let step = cx.call(next, iter, &[])?;
        cx.root(step);
        if !step.is_object() {
            return Err(cx.vm.type_error("Expected a protocol iterator result"));
        }
        let done = prop(cx, step, "done")?;
        if cx.vm.truthy(done) {
            cx.root_reset(mark);
            break;
        }
        let item = prop(cx, step, "value")?;
        values.push(cx.to_string(item)?.to_string());
        cx.root_reset(mark);
    }
    Ok(values)
}

fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() || a.is_empty() {
        return Err(cx.vm.type_error("Expected new WebSocket(url)"));
    }
    let raw = cx.to_string(a[0])?;
    let list = protocols(cx, arg(a, 1))?;
    with_host(cx, |vm, h| {
        let invalid = || "Expected a WebSocket URL without a fragment";
        let url =
            Url::parse_with_base(&raw, &h.page.base).map_err(|_| h.dom_exception(vm, "SyntaxError", invalid()))?;
        let secure = match url.scheme() {
            "http" | "ws" => false,
            "https" | "wss" => true,
            _ => return Err(h.dom_exception(vm, "SyntaxError", invalid())),
        };
        if url.fragment().is_some() {
            return Err(h.dom_exception(vm, "SyntaxError", invalid()));
        }
        let local = match url.host() {
            Some(Host::Domain(d)) => d == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if !secure && h.page.url.scheme() == "https" && !local {
            return Err(h.dom_exception(vm, "SecurityError", "Insecure WebSocket from a secure page"));
        }
        let mut seen = HashSet::new();
        if list.iter().any(|p| !makepad_web_net::ws::valid_protocol(p) || !seen.insert(p)) {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid or duplicate subprotocol"));
        }
        if h.websockets.values().filter(|s| s.ready_state != ReadyState::Closed).count() >= h.config.max_websockets {
            return Err(h.dom_exception(vm, "SecurityError", "WebSocket limit reached"));
        }
        let serialized = url.to_string();
        let tail = &serialized[url.scheme().len()..];
        let http = Url::parse(&format!("{}{tail}", if secure { "https" } else { "http" })).unwrap();
        let url = Url::parse(&format!("{}{tail}", if secure { "wss" } else { "ws" })).unwrap();
        let req = WsHandshakeRequest {
            url: url.clone(),
            protocols: list,
            origin: Some(h.page.origin.clone()),
            cookie: Some(h.worker.cookie_header_for_ws(&http, &h.page.origin)),
            user_agent: h.config.user_agent.clone(),
            random_bytes: h.config.random_bytes,
        };
        let limits = WsLimits { max_message_bytes: h.config.max_ws_message_bytes, ..Default::default() };
        let conn = WsConnection::spawn(SocketWsTransport, req, limits, h.config.wake.clone())
            .map_err(|e| h.dom_exception(vm, "NetworkError", &e.to_string()))?;
        let id = h.fresh_id();
        let obj = h.alloc(vm, HostClass::WebSocket, id, vec![]);
        h.websockets.insert(
            id,
            JsWebSocket {
                obj: obj.as_obj().unwrap(),
                url: url.to_string(),
                http_url: http,
                origin: url.origin().to_string(),
                ready_state: ReadyState::Connecting,
                protocol: String::new(),
                extensions: String::new(),
                binary_type_arraybuffer: false,
                conn: Some(conn),
                listeners: Vec::new(),
            },
        );
        Ok(obj)
    })
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.protos["WebSocket"];
    let ctor = own(vm, proto, "constructor").as_obj().unwrap();
    for (n, key) in ["CONNECTING", "OPEN", "CLOSING", "CLOSED"].into_iter().enumerate() {
        let k = vm.atoms.intern(key);
        for o in [ctor, proto] {
            vm.define_value(o, k, JsValue::from_i32(n as i32), PropFlags(PropFlags::ENUMERABLE));
        }
    }
    macro_rules! read { ($($key:literal),*)=>{$(accessor(vm,proto,$key,Some(|cx,t,_|get(cx,t,$key)),None);)*}; }
    read!("url", "readyState", "bufferedAmount", "extensions", "protocol");
    accessor(
        vm,
        proto,
        "binaryType",
        Some(|cx, t, _| get(cx, t, "binaryType")),
        Some(|cx, t, a| {
            let v = cx.to_string(arg(a, 0))?;
            with_host(cx, |vm, h| {
                let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
                if matches!(v.as_ref(), "arraybuffer" | "blob") {
                    h.websockets.get_mut(&id).unwrap().binary_type_arraybuffer = v.as_ref() == "arraybuffer";
                }
                Ok(JsValue::UNDEFINED)
            })
        }),
    );
    macro_rules! handlers { ($($k:literal),*)=>{$(accessor(vm,proto,concat!("on",$k),
        Some(|cx,t,_|handler(cx,t,$k,None)),Some(|cx,t,a|handler(cx,t,$k,Some(arg(a,0)))));)*}; }
    handlers!("open", "message", "error", "close");
    method(vm, proto, "send", 1, send);
    method(vm, proto, "close", 0, close);
    method(vm, proto, "addEventListener", 2, |cx, t, a| listen(cx, t, a, true));
    method(vm, proto, "removeEventListener", 2, |cx, t, a| listen(cx, t, a, false));
    method(vm, proto, "dispatchEvent", 1, |cx, t, a| dispatch(cx, t, arg(a, 0)));
}
fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let ws = &h.websockets[&h.receiver_id(vm, t, HostClass::WebSocket)?];
        Ok(match key {
            "url" => vm.new_string(&ws.url),
            "readyState" => JsValue::from_i32(ws.ready_state as i32),
            "bufferedAmount" => JsValue::number(ws.conn.as_ref().map_or(0, WsConnection::buffered_amount) as f64),
            "protocol" => vm.new_string(&ws.protocol),
            "extensions" => vm.new_string(&ws.extensions),
            _ => vm.new_string(if ws.binary_type_arraybuffer { "arraybuffer" } else { "blob" }),
        })
    })
}
fn send(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
        match h.websockets[&id].ready_state {
            ReadyState::Connecting => Err(h.dom_exception(vm, "InvalidStateError", "WebSocket is connecting")),
            ReadyState::Open => Ok(Some(id)),
            _ => Ok(None),
        }
    })?;
    if let Some(id) = id {
        let v = arg(a, 0);
        let msg = if let Some(bytes) = cx.vm.as_bytes_view(v) {
            WsMessage::Binary(bytes.to_vec())
        } else if let Some(bytes) = with_host(cx, |vm, h| {
            Ok(h.try_id(vm, v, HostClass::Blob).map(|id| h.host_blobs[&id].slice_bytes().to_vec()))
        })? {
            WsMessage::Binary(bytes)
        } else {
            WsMessage::Text(cx.to_string(v)?.to_string())
        };
        with_host(cx, |vm, h| {
            if let Some(conn) = h.websockets.get(&id).and_then(|s| s.conn.as_ref()) {
                conn.send(msg).map_err(|e| h.dom_exception(vm, "QuotaExceededError", &e.to_string()))?;
            }
            Ok(())
        })?;
    }
    Ok(JsValue::UNDEFINED)
}
fn close(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let code = if arg(a, 0).is_undefined() { None } else { Some(cx.to_integer(a[0])?.rem_euclid(65536.) as u16) };
    let reason = if arg(a, 1).is_undefined() { String::new() } else { cx.to_string(a[1])?.to_string() };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
        if !matches!(code, None | Some(1000 | 3000..=4999)) {
            return Err(h.dom_exception(vm, "InvalidAccessError", "Invalid WebSocket close code"));
        }
        if reason.len() > 123 {
            return Err(h.dom_exception(vm, "SyntaxError", "Close reason exceeds 123 bytes"));
        }
        let ws = h.websockets.get_mut(&id).unwrap();
        if matches!(ws.ready_state, ReadyState::Connecting | ReadyState::Open) {
            ws.ready_state = ReadyState::Closing;
            if let Some(c) = &ws.conn {
                c.close(code, reason);
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn handler(cx: &mut JsContext, t: JsValue, kind: &str, value: Option<JsValue>) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
        let serial = h.fresh_id();
        let listeners = &mut h.websockets.get_mut(&id).unwrap().listeners;
        let old = listeners.iter().position(|l| l.kind == kind && l.handler);
        if let Some(v) = value {
            if vm.is_callable(v) {
                let callback = v.as_obj().unwrap();
                if let Some(i) = old {
                    listeners[i].callback = callback;
                } else {
                    listeners.push(Listener {
                        id: serial,
                        kind: kind.into(),
                        callback,
                        once: false,
                        capture: false,
                        passive: false,
                        handler: true,
                    });
                }
            } else if let Some(i) = old {
                listeners.remove(i);
            }
            Ok(JsValue::UNDEFINED)
        } else {
            Ok(old.map_or(JsValue::NULL, |i| JsValue::from_obj(listeners[i].callback)))
        }
    })
}
fn listen(cx: &mut JsContext, t: JsValue, a: &[JsValue], add: bool) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 0))?.to_string();
    let cb = arg(a, 1);
    if !cx.vm.is_callable(cb) {
        return Ok(JsValue::UNDEFINED);
    }
    let callback = cb.as_obj().unwrap();
    let opt = arg(a, 2);
    let mut flag = |name| -> JsResult<bool> {
        if !opt.is_object() {
            return Ok(name == "capture" && cx.vm.truthy(opt));
        }
        let v = prop(cx, opt, name)?;
        Ok(cx.vm.truthy(v))
    };
    let (capture, once, passive) = (flag("capture")?, add && flag("once")?, add && flag("passive")?);
    let signal = if add { parse_signal_opt(cx, opt)? } else { None };
    with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
        let serial = h.fresh_id();
        let ls = &mut h.websockets.get_mut(&id).unwrap().listeners;
        if let Some(i) =
            ls.iter().position(|l| !l.handler && l.kind == kind && l.capture == capture && l.callback == callback)
        {
            if !add {
                ls.remove(i);
            }
        } else if add {
            let hook = AbortHook::RemoveWsListener { ws_id: id, listener_id: serial };
            if signal.is_none_or(|sig| attach_abort_hook(h, sig, hook)) {
                h.websockets.get_mut(&id).unwrap().listeners.push(
                    Listener { id: serial, kind, callback, once, capture, passive, handler: false }
                );
            }
        }
        Ok(JsValue::UNDEFINED)
    })
}
pub(crate) fn remove_ws_listener(h: &mut WebHost, ws_id: u64, listener_id: u64) {
    if let Some(ws) = h.websockets.get_mut(&ws_id) {
        ws.listeners.retain(|l| l.id != listener_id);
    }
}
fn dispatch(cx: &mut JsContext, t: JsValue, event: JsValue) -> JsResult<JsValue> {
    let mark = cx.root_mark();
    cx.root(t);
    cx.root(event);
    let setup = with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
        let eid = h.receiver_id(vm, event, HostClass::Event)?;
        let e = h.live_events.get_mut(&eid).unwrap();
        if e.dispatching {
            return Err(h.dom_exception(vm, "InvalidStateError", "Event already being dispatched"));
        }
        e.dispatching = true;
        e.target = t;
        e.current = t;
        e.event.phase = EventPhase::AtTarget;
        let ls = &h.websockets[&id].listeners;
        let ids = [true, false]
            .into_iter()
            .flat_map(|capture| ls.iter().filter(move |l| l.capture == capture))
            .filter(|l| l.kind == e.event.event_type)
            .map(|l| l.id)
            .collect::<Vec<_>>();
        h.event_dispatch_depth += 1;
        Ok((id, eid, ids))
    });
    let (id, eid, ids) = match setup {
        Ok(state) => state,
        Err(e) => { cx.root_reset(mark); return Err(e); }
    };
    let result = (|| {
        for serial in ids {
            let cb = with_host(cx, |_, h| {
                let e = h.live_events.get_mut(&eid).unwrap();
                if e.stop_immediate {
                    return Ok(None);
                }
                let ls = &mut h.websockets.get_mut(&id).unwrap().listeners;
                let Some(i) = ls.iter().position(|l| l.id == serial) else { return Ok(None) };
                let cb = ls[i].callback;
                e.in_passive = ls[i].passive;
                if ls[i].once {
                    ls.remove(i);
                }
                Ok(Some(cb))
            })?;
            if let Some(cb) = cb {
                match cx.call(JsValue::from_obj(cb), t, &[event]) {
                    Err(JsException::Thrown(v)) => {
                        let thrown = cx.root_mark();
                        cx.root(v);
                        let reported = report_throw(cx, v);
                        cx.root_reset(thrown);
                        reported?;
                    }
                    Err(e) => return Err(e),
                    Ok(_) => {}
                }
            }
        }
        Ok(())
    })();
    let allowed = with_host(cx, |_, h| {
        let e = h.live_events.get_mut(&eid).unwrap();
        e.finish_dispatch();
        h.event_dispatch_depth -= 1;
        Ok(JsValue::from_bool(!e.event.default_prevented()))
    });
    cx.root_reset(mark);
    result.and(allowed)
}

impl PageSession {
    pub(crate) fn poll_websockets(&mut self, events: &mut Events) {
        let doc = self.document;
        let sockets: Vec<_> =
            self.host.websockets.iter().filter_map(|(&id, s)| s.conn.is_some().then_some(id)).collect();
        for id in sockets {
            // Snapshot this turn's work. A busy peer yields to timers and rendering.
            for index in 0..32 {
                let Some(event) =
                    self.host.websockets.get(&id).and_then(|s| s.conn.as_ref()).and_then(WsConnection::try_recv)
                else {
                    break;
                };
                self.set_fuel(self.config.turn_ops_budget);
                let Some(js) = &mut self.js else { return };
                let result = js.with_context(Some(&mut self.host), |cx| {
                    let pair = with_host(cx, |vm, h| {
                        let ws = h.websockets.get_mut(&id).unwrap();
                        let target = JsValue::from_obj(ws.obj);
                        let (kind, class) = match &event {
                            WsEvent::Open { protocol, extensions, set_cookies } => {
                                for cookie in set_cookies {
                                    h.worker.set_cookie_from_ws(&ws.http_url, &h.page.origin, cookie);
                                }
                                if ws.ready_state != ReadyState::Connecting { return Ok(None); }
                                ws.protocol = protocol.clone();
                                ws.extensions = extensions.clone();
                                ws.ready_state = ReadyState::Open;
                                ("open", "Event")
                            }
                            WsEvent::Message(_) if ws.ready_state != ReadyState::Open => return Ok(None),
                            WsEvent::Message(_) => ("message", "MessageEvent"),
                            WsEvent::Error(_) => ("error", "Event"),
                            WsEvent::Closed { .. } => {
                                ws.ready_state = ReadyState::Closed;
                                ws.conn.take();
                                ("close", "CloseEvent")
                            }
                        };
                        let origin = ws.origin.clone();
                        let arraybuffer = ws.binary_type_arraybuffer;
                        let (_, ev) = h.new_event(vm, class, LiveEvent::new(kind, false, false, JsValue::NULL));
                        let obj = ev.as_obj().unwrap();
                        match event {
                            WsEvent::Message(msg) => {
                                let data = match msg {
                                    WsMessage::Text(s) => vm.new_string(&s),
                                    WsMessage::Binary(b) if arraybuffer => JsValue::from_obj(vm.new_array_buffer(b)),
                                    WsMessage::Binary(b) => alloc_blob(vm, h, BlobData::new(b, "")),
                                };
                                field(vm, obj, "data", data);
                                let v = vm.new_string(&origin);
                                field(vm, obj, "origin", v);
                                let empty = vm.new_string("");
                                field(vm, obj, "lastEventId", empty);
                                field(vm, obj, "source", JsValue::NULL);
                                let ports = vm.new_array(vec![]);
                                field(vm, obj, "ports", JsValue::from_obj(ports));
                            }
                            WsEvent::Closed { code, reason, was_clean } => {
                                field(vm, obj, "code", JsValue::from_i32(i32::from(code)));
                                let v = vm.new_string(&reason);
                                field(vm, obj, "reason", v);
                                field(vm, obj, "wasClean", JsValue::from_bool(was_clean));
                            }
                            _ => {}
                        }
                        Ok(Some((target, ev)))
                    })?;
                    if let Some((target, ev)) = pair {
                        dispatch(cx, target, ev)?;
                    }
                    Ok(())
                });
                self.record_ops();
                if let Err(e) = result {
                    self.report_error(e);
                }
                self.microtasks(events);
                self.after_turn(events);
                if self.document != doc {
                    return;
                }
                if index == 31 {
                    if let Some(wake) = &self.config.wake {
                        wake();
                    }
                }
            }
        }
    }
}
