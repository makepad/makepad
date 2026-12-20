use crate::blob_js::{alloc_blob, BlobData};
use crate::events_js::{CloseFields, LiveEvent};
use crate::fetch_js::{attach_abort_hook, parse_signal_opt, AbortHook};
use crate::frames::FrameTask;
use crate::js_host::{accessor, arg, field, method, own, prop, report_throw, host_parts, with_host, HostClass, WebHost};
use crate::session::{Events, PageSession};
use makepad_js::{error::JsResult, vm::Vm};
use makepad_js::{object::SlotValue, Atom, GcTracer, JsContext, JsException, JsValue, NativeCallback, ObjId, PropFlags};
use makepad_web_dom::{EventPhase, NodeId};
use makepad_web_net::{
    with_initiator, AddressSpace, CancelToken, H2Profile, Host, SocketWsTransport, Url, WsConnection, WsError, WsEvent, WsHandshakeRequest, WsLimits, WsMessage, WsStream,
    WsTransport,
};
use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, TcpStream};
use std::sync::atomic::{fence, AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, Thread};
use std::time::Duration;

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
    /// The window the constructor is of: its events are made there, and end with its document.
    owner: FrameTask,
    url: String,
    http_url: Url,
    top_origin: makepad_web_net::Origin,
    origin: String,
    ready_state: ReadyState,
    protocol: String,
    extensions: String,
    binary_type_arraybuffer: bool,
    /// `bufferedAmount`: what the network had not sent when this task began, and what this
    /// task queued since.
    buffered: usize,
    cancel: CancelToken,
    conn: Option<WsConnection>,
    /// The events of a connection that failed before it was dialled (a blocked port, mixed content).
    failed: VecDeque<WsEvent>,
    listeners: Vec<Listener>,
    /// For the socket under a `WebSocketStream`, whose `obj` page script never sees.
    stream: Option<StreamSide>,
}
/// The script of a `WebSocketStream` takes one message for each it asked for; the others wait in
/// the network.
struct StreamSide {
    /// Called with what happens to the connection.
    notify: ObjId,
    flow: Arc<Flow>,
    /// Script asked for a message.
    wants: bool,
    /// The next message, which script did not ask for yet.
    next: Option<WsMessage>,
    /// Script waits for what it wrote last to fit [`SEND_BUFFER`].
    writing: bool,
}
/// What a connection may hold unsent before a `WebSocketStream` waits to write more.
const SEND_BUFFER: usize = 64 * 1024;

impl JsWebSocket {
    /// Ends the connection without a word to script.
    fn abort(&mut self) {
        self.cancel.cancel();
        self.conn.take();
        self.failed.clear();
        if let Some(stream) = &mut self.stream {
            stream.next = None;
            stream.writing = false;
            stream.flow.close();
        }
        self.ready_state = ReadyState::Closed;
    }
    pub fn keep_alive(&self) -> bool {
        let events_due = self.ready_state != ReadyState::Closed || self.conn.is_some() || !self.failed.is_empty();
        (events_due && (!self.listeners.is_empty() || self.stream.is_some()))
            || self.conn.as_ref().is_some_and(|c| c.buffered_amount() > 0)
    }
    /// The next thing that happened to the socket, at the start of a task.
    fn next_event(&mut self) -> Option<WsEvent> {
        if let Some(conn) = &self.conn {
            self.buffered = conn.buffered_amount();
        }
        if let Some(event) = self.failed.pop_front() {
            return Some(event);
        }
        let Some(stream) = &mut self.stream else { return self.conn.as_ref()?.try_recv() };
        let event = stream.next.take().map(WsEvent::Message).or_else(|| self.conn.as_ref()?.try_recv())?;
        match event {
            WsEvent::Message(message) if self.ready_state == ReadyState::Open && !stream.wants => {
                stream.next = Some(message);
                None
            }
            event => {
                stream.wants &= !matches!(event, WsEvent::Message(_));
                stream.flow.taken();
                Some(event)
            }
        }
    }
    /// Whether what a `WebSocketStream` wrote fits the send buffer. Until all of it has left, the
    /// connection tells of its progress.
    fn has_room(&self) -> bool {
        let (Some(conn), Some(stream)) = (&self.conn, &self.stream) else { return false };
        stream.flow.sending.store(true, Ordering::Relaxed);
        // Either the amount read next counts the network's last write, or the network sees the
        // flag after it.
        fence(Ordering::SeqCst);
        let unsent = conn.buffered_amount();
        stream.flow.sending.store(unsent > 0, Ordering::Relaxed);
        unsent <= SEND_BUFFER
    }
    pub fn trace(&self, tr: &mut GcTracer<'_>) {
        for listener in &self.listeners {
            tr.mark_obj(listener.callback);
        }
        if let Some(stream) = &self.stream {
            tr.mark_obj(stream.notify);
        }
    }
}
impl Drop for JsWebSocket {
    fn drop(&mut self) { self.abort(); }
}
impl WebHost {
    pub fn abort_websockets(&mut self) {
        self.websockets.values_mut().for_each(JsWebSocket::abort);
    }
}

/// What a `WebSocketStream` and the thread of its connection tell each other, for backpressure in
/// both directions.
#[derive(Default)]
struct Flow {
    /// Events the connection has for script that script did not take. While there are any, the
    /// connection reads no more from the network. An event may be taken before it is counted.
    held: AtomicIsize,
    /// Script wrote what has not all left.
    sending: AtomicBool,
    /// Reading goes on whatever is held, to reach the end of the closing handshake.
    closing: AtomicBool,
    reader: OnceLock<Thread>,
}
impl Flow {
    fn taken(&self) {
        if self.held.fetch_sub(1, Ordering::AcqRel) <= 1 {
            self.resume();
        }
    }
    fn close(&self) {
        self.closing.store(true, Ordering::Release);
        self.resume();
    }
    fn resume(&self) {
        if let Some(reader) = self.reader.get() {
            reader.unpark();
        }
    }
}

/// The page's WebSocket dial ([`crate::RuntimeConfig::ws_transport`]), shared by its sockets.
struct Dial {
    transport: Arc<dyn WsTransport>,
    cancel: CancelToken,
    /// Where the document that dials came from.
    initiator: AddressSpace,
    /// For a `WebSocketStream`, with what wakes the page.
    flow: Option<(Arc<Flow>, Option<crate::WakeFn>)>,
}
impl Dial {
    fn metered(&self, stream: Box<dyn WsStream>) -> Box<dyn WsStream> {
        let reader = thread::current();
        if let Some((flow, _)) = &self.flow { let _ = flow.reader.set(reader.clone()); }
        let socket = stream.socket();
        let cancel = self.cancel.on_cancel(move || {
            if let Some(tcp) = &socket { let _ = tcp.shutdown(Shutdown::Both); }
            reader.unpark();
        });
        Box::new(Metered { stream, flow: self.flow.clone(), _cancel: cancel, wrote: false, timeout: Cell::default() })
    }

    fn check(&self) -> Result<(), WsError> {
        if self.cancel.is_cancelled() { return Err(io::Error::from(io::ErrorKind::ConnectionAborted).into()); }
        Ok(())
    }
}
impl WsTransport for Dial {
    fn connect(&self, url: &Url, timeout: Duration) -> Result<Box<dyn WsStream>, WsError> {
        self.check()?;
        with_initiator(self.initiator, || self.transport.connect(url, timeout)).map(|s| self.metered(s))
    }
    fn connect_profiled(&self, url: &Url, timeout: Duration, profile: H2Profile) -> Result<Box<dyn WsStream>, WsError> {
        self.check()?;
        with_initiator(self.initiator, || self.transport.connect_profiled(url, timeout, profile)).map(|s| self.metered(s))
    }
    fn allow_http1_fallback(&self) -> bool { self.transport.allow_http1_fallback() }
}

/// A connection that reads only while script keeps up, and wakes the page as its writes leave.
struct Metered {
    stream: Box<dyn WsStream>,
    flow: Option<(Arc<Flow>, Option<crate::WakeFn>)>,
    _cancel: Arc<dyn Fn() + Send + Sync>,
    wrote: bool,
    timeout: Cell<Option<Duration>>,
}
impl Read for Metered {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let Some((flow, _)) = &self.flow else { return self.stream.read(out) };
        // HTTP/2 sends on the credit that it reads.
        let needed = flow.closing.load(Ordering::Acquire) || (self.stream.is_http2() && flow.sending.load(Ordering::Relaxed));
        if flow.held.load(Ordering::Acquire) > 0 && !needed {
            match self.timeout.get() {
                Some(timeout) => thread::park_timeout(timeout),
                None => thread::park(),
            }
            // The socket may still be readable. Do not rearm the socket watcher.
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.stream.read(out)
    }
}
impl Write for Metered {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.stream.write(data)?;
        self.wrote |= n > 0;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()?;
        // A socket waiting for readability may have no further read at all.
        if std::mem::take(&mut self.wrote) {
            if let Some((flow, Some(wake))) = &self.flow {
                fence(Ordering::SeqCst);
                if flow.sending.load(Ordering::Relaxed) { wake(); }
            }
        }
        Ok(())
    }
}
impl WsStream for Metered {
    fn is_http2(&self) -> bool { self.stream.is_http2() }
    fn socket(&self) -> Option<TcpStream> { self.stream.socket() }
    fn peer_ip(&self) -> Option<IpAddr> { self.stream.peer_ip() }
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.timeout.set(timeout);
        self.stream.set_read_timeout(timeout)
    }
    fn shutdown(&mut self) { self.stream.shutdown() }
}

/// The subprotocols of `(DOMString or sequence<DOMString> or WebSocketInit)`.
fn protocols(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<String>> {
    if v.is_undefined() || v.is_null() {
        return Ok(vec![]);
    }
    if !v.is_object() {
        return Ok(vec![cx.to_string(v)?.to_string()]);
    }
    let method = cx.get_v(v, Atom::SYM_ITERATOR)?;
    if !method.is_undefined() && !method.is_null() {
        return strings(cx, v, method);
    }
    let list = prop(cx, v, "protocols")?;
    let list = if list.is_undefined() {
        vec![]
    } else if list.is_object() {
        let method = cx.get_v(list, Atom::SYM_ITERATOR)?;
        strings(cx, list, method)?
    } else {
        return Err(cx.vm.type_error("WebSocketInit.protocols is not a sequence"));
    };
    let space = prop(cx, v, "targetAddressSpace")?;
    if !space.is_undefined() && !matches!(cx.to_string(space)?.as_ref(), "public" | "local" | "loopback") {
        return Err(cx.vm.type_error("Invalid targetAddressSpace"));
    }
    Ok(list)
}
/// A `sequence<DOMString>` read through its iterator `method`.
fn strings(cx: &mut JsContext, v: JsValue, method: JsValue) -> JsResult<Vec<String>> {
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

pub(crate) fn construct(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() || a.is_empty() {
        return Err(cx.vm.type_error("Expected new WebSocket(url)"));
    }
    let raw = cx.to_string(a[0])?;
    let list = protocols(cx, arg(a, 1))?;
    let (vm, h) = host_parts(cx)?;
    let target = Target::new(vm, h, &raw, &list)?;
    dial(vm, h, target, list, None)
}

/// Where a socket goes, and from where.
struct Target {
    doc: NodeId,
    url: Url,
    /// `url` with an HTTP scheme, as cookies and mixed content see it.
    http: Url,
    origin: makepad_web_net::Origin,
    initiator: AddressSpace,
    mixed: bool,
}
impl Target {
    /// Checks a constructor's URL and subprotocols.
    fn new(vm: &mut Vm, h: &WebHost, raw: &str, protocols: &[String]) -> JsResult<Self> {
        // The constructor's own realm gives the base URL and the origin.
        let doc = crate::frame_proxy::current_frame_realm(vm, h).map_or(h.page.doc, |r| r.doc);
        let (base, origin) = if doc == h.page.doc {
            (h.page.base.clone(), h.page.origin.clone())
        } else {
            (h.document_base(doc), h.document_origin(doc))
        };
        let invalid = || "Expected a WebSocket URL without a fragment";
        let url = Url::parse_with_base(raw, &base).map_err(|_| h.dom_exception(vm, "SyntaxError", invalid()))?;
        let secure = match url.scheme() {
            "http" | "ws" => false,
            "https" | "wss" => true,
            _ => return Err(h.dom_exception(vm, "SyntaxError", invalid())),
        };
        if url.fragment().is_some() {
            return Err(h.dom_exception(vm, "SyntaxError", invalid()));
        }
        // Plain sockets to this machine are for the pages that came from it.
        let initiator = h.worker.address_space(&origin);
        let local = initiator == AddressSpace::Local && match url.host() {
            Some(Host::Domain(d)) => d == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        let mut seen = HashSet::new();
        if protocols.iter().any(|p| !makepad_web_net::ws::valid_protocol(p) || !seen.insert(p.to_ascii_lowercase())) {
            return Err(h.dom_exception(vm, "SyntaxError", "Invalid or duplicate subprotocol"));
        }
        let secure_page = h.page.url.scheme() == "https" || h.document_url(doc).scheme() == "https"
            || matches!(&origin, makepad_web_net::Origin::Tuple { scheme, .. } if scheme == "https");
        let serialized = url.to_string();
        let tail = &serialized[url.scheme().len()..];
        Ok(Self {
            mixed: !secure && secure_page && !local,
            http: Url::parse(&format!("{}{tail}", if secure { "https" } else { "http" })).unwrap(),
            url: Url::parse(&format!("{}{tail}", if secure { "wss" } else { "ws" })).unwrap(),
            origin,
            initiator,
            doc,
        })
    }
}

fn message_limits(h: &WebHost) -> WsLimits {
    let mut limits = WsLimits::default();
    limits.max_message_bytes = limits.max_message_bytes.min(h.config.max_ws_message_bytes).min(h.config.max_js_heap_bytes);
    limits
}

/// Check the extra network copy, including the bytes still waiting to leave,
/// before making it. The network owns and counts the copy until the write.
fn outgoing(cx: &mut JsContext, socket: JsValue, v: JsValue, allow_blob: bool) -> JsResult<WsMessage> {
    let blob = with_host(cx, |vm, h| Ok(h.try_id(vm, v, HostClass::Blob).filter(|_| allow_blob)))?;
    let text = if blob.is_none() && cx.vm.as_bytes_view(v).is_none() {
        Some(cx.to_string(v)?)
    } else { None };
    let (vm, h) = host_parts(cx)?;
    let ws = &h.websockets[&h.receiver_id(vm, socket, HostClass::WebSocket)?];
    let size = match (&text, blob) {
        (Some(s), _) => s.len(),
        (_, Some(id)) => h.host_blobs[&id].len(),
        _ => vm.as_bytes_view(v).map_or(0, <[u8]>::len),
    };
    if ws.ready_state == ReadyState::Open {
        let queued = ws.conn.as_ref().map_or(0, WsConnection::buffered_amount);
        if size > message_limits(h).max_message_bytes || size.saturating_add(queued) > h.config.max_js_heap_bytes {
            return Err(h.dom_exception(vm, "QuotaExceededError", "WebSocket send exceeds its byte budget"));
        }
    }
    vm.check_alloc(size)?;
    Ok(match (text, blob) {
        (Some(s), _) => WsMessage::Text(s.to_string()),
        (_, Some(id)) => WsMessage::Binary(
            h.host_blobs[&id].bytes().map_err(|e| crate::blob_js::read_error(vm, h, e))?.into_owned(),
        ),
        _ => WsMessage::Binary(vm.as_bytes_view(v).unwrap_or_default().to_vec()),
    })
}

fn incoming(vm: &mut Vm, h: &mut WebHost, message: WsMessage, arraybuffer: bool) -> JsResult<JsValue> {
    match message {
        WsMessage::Text(s) => {
            vm.check_string_len(s.len())?;
            Ok(vm.new_string(&s))
        }
        WsMessage::Binary(bytes) => {
            vm.check_alloc(bytes.len())?;
            if arraybuffer {
                vm.check_block_len(bytes.len())?;
                Ok(JsValue::from_obj(vm.new_array_buffer(bytes)))
            } else {
                let blob = alloc_blob(vm, h, BlobData::new(bytes, ""));
                vm.set_object_proto(blob.as_obj().unwrap(), Some(h.proto(vm, "Blob")));
                Ok(blob)
            }
        }
    }
}

/// Starts a connection and returns its socket; `notify` is the script of a `WebSocketStream`.
fn dial(vm: &mut Vm, h: &mut WebHost, target: Target, protocols: Vec<String>, notify: Option<ObjId>) -> JsResult<JsValue> {
    if h.websockets.values().filter(|s| s.ready_state != ReadyState::Closed).count() >= h.config.max_websockets {
        return Err(h.dom_exception(vm, "SecurityError", "WebSocket limit reached"));
    }
    let Target { doc, url, http, origin, initiator, mixed } = target;
    let owner = crate::frame_proxy::current_frame_realm(vm, h)
        .map_or_else(|| FrameTask::root(h), |r| FrameTask::in_realm(h, r));
    if !h.frame_task_live(owner) {
        return Err(h.dom_exception(vm, "InvalidStateError", "The WebSocket document is inactive"));
    }
    h.settle_meta_policies(doc);
    let allowed = h.csp_allows_request(doc, &crate::csp::Request::new(&url, crate::csp::Destination::Connect), Some(vm));
    let top_origin = crate::cookie_store_js::top_origin(h, doc);
    let req = WsHandshakeRequest {
        url: url.clone(),
        protocols,
        cookie: Some(h.worker.cookie_header_for_ws(&http, &top_origin)),
        origin: Some(origin),
        user_agent: h.config.effective_user_agent().to_owned(),
        random_bytes: h.config.random_bytes,
    };
    let limits = message_limits(h);
    let mut wake = h.config.wake.clone();
    let flow = notify.map(|_| Arc::new(Flow::default()));
    let transport = h.config.ws_transport.clone().unwrap_or_else(|| Arc::new(SocketWsTransport));
    let cancel = CancelToken::new();
    let transport = Dial { transport, initiator, cancel: cancel.clone(), flow: flow.clone().map(|flow| (flow, wake.clone())) };
    if let Some(flow) = flow.clone() {
        // Called after each event: that is what counts them.
        let page = wake.take();
        wake = Some(Arc::new(move || {
            flow.held.fetch_add(1, Ordering::AcqRel);
            if let Some(page) = &page { page(); }
        }));
    }
    // Mixed content and a blocked port fail the connection, not the constructor.
    let dialled = if !allowed {
        Err("refused by Content-Security-Policy".to_string())
    } else if mixed {
        Err("an insecure WebSocket from a secure page is blocked".to_string())
    } else {
        h.worker.network().enter(|| WsConnection::spawn(transport, req, limits, wake)).map_err(|e| e.to_string())
    };
    let (conn, failed) = match dialled {
        Ok(conn) => (Some(conn), VecDeque::new()),
        Err(why) => {
            h.console(2, format!("WebSocket connection to '{url}' failed: {why}"));
            (None, VecDeque::from([WsEvent::Error(why), WsEvent::Closed { code: 1006, reason: String::new(), was_clean: false }]))
        }
    };
    let id = h.fresh_id();
    let obj = h.alloc(vm, HostClass::WebSocket, id, vec![]);
    h.websockets.insert(
        id,
        JsWebSocket {
            obj: obj.as_obj().unwrap(),
            owner,
            url: url.to_string(),
            http_url: http,
            top_origin,
            origin: url.origin().to_string(),
            ready_state: ReadyState::Connecting,
            protocol: String::new(),
            extensions: String::new(),
            binary_type_arraybuffer: false,
            buffered: 0,
            cancel,
            conn,
            failed,
            listeners: Vec::new(),
            stream: notify.zip(flow).map(|(notify, flow)| StreamSide { notify, flow, wants: false, next: None, writing: false }),
        },
    );
    Ok(obj)
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let proto = h.bootstrap_root_proto("WebSocket");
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
            let (vm, h) = host_parts(cx)?;
            let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
            if matches!(v.as_ref(), "arraybuffer" | "blob") {
                h.websockets.get_mut(&id).unwrap().binary_type_arraybuffer = v.as_ref() == "arraybuffer";
            }
            Ok(JsValue::UNDEFINED)
        }),
    );
    crate::events_js::event_handlers!(vm, proto, handler; "open", "message", "error", "close");
    method(vm, proto, "send", 1, send);
    method(vm, proto, "close", 0, close);
    method(vm, proto, "addEventListener", 2, |cx, t, a| listen(cx, t, a, true));
    method(vm, proto, "removeEventListener", 2, |cx, t, a| listen(cx, t, a, false));
    method(vm, proto, "dispatchEvent", 1, |cx, t, a| dispatch(cx, t, arg(a, 0)));
    install_stream(vm, h);
}
fn get(cx: &mut JsContext, t: JsValue, key: &str) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let ws = &h.websockets[&h.receiver_id(vm, t, HostClass::WebSocket)?];
    Ok(match key {
        "url" => vm.new_string(&ws.url),
        "readyState" => JsValue::from_i32(ws.ready_state as i32),
        "bufferedAmount" => JsValue::number(ws.buffered as f64),
        "protocol" => vm.new_string(&ws.protocol),
        "extensions" => vm.new_string(&ws.extensions),
        _ => vm.new_string(if ws.binary_type_arraybuffer { "arraybuffer" } else { "blob" }),
    })
}
fn send(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = with_host(cx, |vm, h| h.receiver_id(vm, t, HostClass::WebSocket))?;
    let Some(&v) = a.first() else { return Err(cx.vm.type_error("WebSocket.send needs 1 argument")) };
    let msg = outgoing(cx, t, v, true)?;
    let (vm, h) = host_parts(cx)?;
    let ws = h.websockets.get_mut(&id).unwrap();
    if ws.ready_state == ReadyState::Connecting {
        return Err(h.dom_exception(vm, "InvalidStateError", "WebSocket is connecting"));
    }
    let size = match &msg { WsMessage::Text(s) => s.len(), WsMessage::Binary(b) => b.len() };
    // A closing socket drops the data, but still counts it.
    let sent = match &ws.conn {
        Some(conn) if ws.ready_state == ReadyState::Open => conn.send(msg),
        _ => Ok(()),
    };
    if sent.is_ok() {
        ws.buffered = ws.buffered.saturating_add(size);
    }
    sent.map(|()| JsValue::UNDEFINED).map_err(|e| h.dom_exception(vm, "QuotaExceededError", &e.to_string()))
}
fn close(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    // `[Clamp] unsigned short`: NaN is 0.
    let code = if arg(a, 0).is_undefined() { None } else { Some(cx.to_number(a[0])?.clamp(0., 65535.).round_ties_even() as u16) };
    let reason = if arg(a, 1).is_undefined() { String::new() } else { cx.to_string(a[1])?.to_string() };
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
    if !matches!(code, None | Some(1000 | 3000..=4999)) {
        return Err(h.dom_exception(vm, "InvalidAccessError", "Invalid WebSocket close code"));
    }
    if reason.len() > 123 {
        return Err(h.dom_exception(vm, "SyntaxError", "Close reason exceeds 123 bytes"));
    }
    let ws = h.websockets.get_mut(&id).unwrap();
    if ws.ready_state == ReadyState::Connecting {
        // A pending dial cannot send a Close frame. Release the page even
        // if a custom transport has not yet returned its socket.
        if ws.conn.is_some() {
            ws.abort();
            ws.failed.push_back(WsEvent::Error("Closed during handshake".into()));
            ws.failed.push_back(WsEvent::Closed { code: 1006, reason: String::new(), was_clean: false });
        }
        ws.ready_state = ReadyState::Closing;
        if let Some(wake) = &h.config.wake { wake(); }
    } else if ws.ready_state == ReadyState::Open {
        // An open socket finishes the closing handshake before teardown.
        ws.ready_state = ReadyState::Closing;
        if let Some(c) = &ws.conn {
            c.close(code, reason);
        }
    }
    Ok(JsValue::UNDEFINED)
}
fn handler(cx: &mut JsContext, t: JsValue, kind: &str, value: Option<JsValue>) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let id = h.receiver_id(vm, t, HostClass::WebSocket)?;
    let serial = h.fresh_id();
    let listeners = &mut h.websockets.get_mut(&id).unwrap().listeners;
    let old = listeners.iter().position(|l| l.kind == kind && l.handler);
    if let Some(v) = value {
        // `[LegacyTreatNonObjectAsNull]`: any object is kept; only a callable one runs.
        if let Some(callback) = v.as_obj() {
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
}
fn listen(cx: &mut JsContext, t: JsValue, a: &[JsValue], add: bool) -> JsResult<JsValue> {
    let kind = cx.to_string(arg(a, 0))?.to_string();
    // A function, or an object with `handleEvent`.
    let Some(callback) = arg(a, 1).as_obj() else { return Ok(JsValue::UNDEFINED) };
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
    let (vm, h) = host_parts(cx)?;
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
                let (cb, handler) = (ls[i].callback, ls[i].handler);
                e.in_passive = ls[i].passive;
                if ls[i].once {
                    ls.remove(i);
                }
                Ok(Some((JsValue::from_obj(cb), handler)))
            })?;
            if let Some((cb, _)) = cb.filter(|&(cb, handler)| !handler || cx.vm.is_callable(cb)) {
                match crate::events_js::call_listener(cx, cb, t, event) {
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

/// Runs the getter of a [`STREAM_INTERFACES`] global: the interfaces, then the one asked for.
fn stream_interface(cx: &mut JsContext, t: JsValue, name: &str) -> JsResult<JsValue> {
    crate::cssom_extra::geometry::in_window_realm(cx, t, |cx| {
        let global = cx.vm.global;
        let key = cx.vm.atoms.intern(name);
        if matches!(cx.vm.get_own(global, key), Some((SlotValue::Accessor { .. }, _))) {
            let natives = cx.vm.alloc_ordinary(None);
            let mark = cx.root_mark();
            cx.root(JsValue::from_obj(natives));
            for (name, len, f) in STREAM_NATIVES {
                method(cx.vm, natives, name, *len, *f);
            }
            let define = crate::cache_js::compile_function(cx, STREAM_INTERFACES, "WebSocketStream")?;
            cx.call(JsValue::from_obj(define), JsValue::UNDEFINED, &[JsValue::from_obj(natives)])?;
            cx.root_reset(mark);
        }
        Ok(own(cx.vm, global, name))
    })
}
/// `WebSocketStream` and `WebSocketError`, accessors until one is first read.
fn install_stream(vm: &mut Vm, h: &WebHost) {
    if h.config.wire_profile == crate::WireProfile::SafariMacOs {
        return;
    }
    macro_rules! lazy { ($($name:literal),*) => {$(
        let key = vm.atoms.intern($name);
        let get: NativeCallback = |cx, t, _| stream_interface(cx, t, $name);
        let set: NativeCallback = |cx, _, a| {
            let (global, key) = (cx.vm.global, cx.vm.atoms.intern($name));
            cx.vm.define_value(global, key, arg(a, 0), PropFlags::HIDDEN);
            Ok(JsValue::UNDEFINED)
        };
        for (f, getter) in [(get, true), (set, false)] {
            let f = vm.new_native_fn($name, u16::from(!getter), f, false);
            vm.define_accessor(vm.global, key, f, getter, PropFlags(PropFlags::CONFIGURABLE));
        }
    )*} }
    lazy!("WebSocketStream", "WebSocketError");
}

/// What [`STREAM_INTERFACES`] does to the socket under a stream.
const STREAM_NATIVES: &[(&str, u16, NativeCallback)] = &[
    // `open(url, protocols, notify)`: the socket and its URL. Without `notify`, only checks them.
    ("open", 3, |cx, _, a| {
        let raw = cx.to_string(arg(a, 0))?;
        let list = cx.vm.dense_elements(arg(a, 1).as_obj().expect("a list")).cloned().unwrap_or_default();
        let list = list.into_iter().map(|p| Ok(cx.to_string(p)?.to_string())).collect::<JsResult<Vec<_>>>()?;
        let (vm, h) = host_parts(cx)?;
        let target = Target::new(vm, h, &raw, &list)?;
        let url = vm.new_string(&target.url.to_string());
        let socket = match arg(a, 2).as_obj() {
            Some(notify) => dial(vm, h, target, list, Some(notify))?,
            None => JsValue::NULL,
        };
        Ok(JsValue::from_obj(vm.new_array(vec![socket, url])))
    }),
    // `want(socket)`: script takes a message.
    ("want", 1, |cx, _, a| with_host(cx, |vm, h| {
        let Some((_, stream)) = stream_side(vm, h, arg(a, 0))? else { return Ok(JsValue::UNDEFINED) };
        stream.wants = true;
        // The wake of one that came before is spent.
        if stream.next.is_some() || stream.flow.held.load(Ordering::Acquire) > 0 {
            if let Some(wake) = &h.config.wake { wake(); }
        }
        Ok(JsValue::UNDEFINED)
    })),
    // `write(socket, chunk)`: whether the message fits the send buffer; if not, script is
    // notified when it does.
    ("write", 2, |cx, _, a| {
        let chunk = arg(a, 1);
        if let Some(buffer) = chunk.as_obj().filter(|&o| cx.vm.is_buffer_source(o)) {
            let backing = if cx.vm.is_array_buffer(buffer) { chunk } else { prop(cx, chunk, "buffer")? };
            let shared = backing.as_obj().is_some_and(|b| cx.vm.shared_block(b).is_some());
            if shared || cx.vm.is_resizable_buffer_source(buffer) {
                return Err(cx.vm.type_error("A message must not be on a shared or resizable buffer"));
            }
        }
        let message = outgoing(cx, arg(a, 0), chunk, false)?;
        let (vm, h) = host_parts(cx)?;
        let Some((ready_state, _)) = stream_side(vm, h, arg(a, 0))? else { return Ok(JsValue::FALSE) };
        if ready_state != ReadyState::Open {
            return Err(h.dom_exception(vm, "InvalidStateError", "The WebSocket is closing or closed"));
        }
        let ws = h.websockets.get_mut(&h.receiver_id(vm, arg(a, 0), HostClass::WebSocket)?).unwrap();
        match ws.conn.as_ref().map(|conn| conn.send(message)) {
            // Over, as script is about to hear: the message stays unsent until then.
            None | Some(Err(WsError::Io(_))) => return Ok(JsValue::FALSE),
            Some(Err(e)) => return Err(h.dom_exception(vm, "QuotaExceededError", &e.to_string())),
            Some(Ok(())) => {}
        }
        let room = ws.has_room();
        if let Some(stream) = &mut ws.stream {
            stream.writing = !room;
        }
        Ok(JsValue::from_bool(room))
    }),
    // `close(socket, code, reason)`: starts the closing handshake, with no code for `null`.
    ("close", 3, |cx, _, a| {
        let code = arg(a, 1).as_number().map(|code| code as u16);
        let reason = cx.to_string(arg(a, 2))?.to_string();
        let (vm, h) = host_parts(cx)?;
        let id = h.receiver_id(vm, arg(a, 0), HostClass::WebSocket)?;
        let ws = h.websockets.get_mut(&id).unwrap();
        if ws.ready_state == ReadyState::Open {
            ws.ready_state = ReadyState::Closing;
            if let Some(conn) = &ws.conn { conn.close(code, reason); }
            if let Some(stream) = &ws.stream { stream.flow.close(); }
            if let Some(wake) = &h.config.wake { wake(); }
        }
        Ok(JsValue::UNDEFINED)
    }),
    // `abort(socket)`: drops the connection and what it has for script.
    ("abort", 1, |cx, _, a| with_host(cx, |vm, h| {
        let id = h.receiver_id(vm, arg(a, 0), HostClass::WebSocket)?;
        let ws = h.websockets.get_mut(&id).unwrap();
        ws.abort();
        Ok(JsValue::UNDEFINED)
    })),
];
fn stream_side<'a>(vm: &mut Vm, h: &'a mut WebHost, socket: JsValue) -> JsResult<Option<(ReadyState, &'a mut StreamSide)>> {
    let id = h.receiver_id(vm, socket, HostClass::WebSocket)?;
    let ws = h.websockets.get_mut(&id).unwrap();
    Ok(ws.stream.as_mut().map(|stream| (ws.ready_state, stream)))
}

/// The interfaces of the WebSocketStream proposal, over the natives above and the streams of
/// the window. A socket's state `s` goes `connecting`, `open`, `closing`, `closed`.
const STREAM_INTERFACES: &str = r#"(() => N => {
'use strict';
const Domx = DOMException, RS = ReadableStream, WS = WritableStream, Signal = AbortSignal, Bytes = Uint8Array;
const call = Function.prototype.call;
const then = call.bind(Promise.prototype.then);
const wellFormed = call.bind(String.prototype.toWellFormed);
const listen = call.bind(EventTarget.prototype.addEventListener);
const unlisten = call.bind(EventTarget.prototype.removeEventListener);
const get = (c, key) => call.bind(Object.getOwnPropertyDescriptor(c.prototype, key).get);
const aborted = get(Signal, 'aborted'), reasonOf = get(Signal, 'reason');
const usv = v => wellFormed(`${v}`);
const slots = new WeakMap(), errors = new WeakMap();
const slot = (map, o) => {
    const s = map.get(o);
    if (!s) throw new TypeError('Illegal invocation');
    return s;
};
const dictionary = v => {
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object' && typeof v !== 'function') throw new TypeError('The provided value is not a dictionary.');
    return v;
};
const utf8Length = s => {
    let n = 0;
    for (const c of s) { const p = c.codePointAt(0); n += p < 0x80 ? 1 : p < 0x800 ? 2 : p < 0x10000 ? 3 : 4; }
    return n;
};
// A WebSocketCloseInfo, checked.
function closeInfo(v) {
    const { closeCode, reason } = dictionary(v);
    let code = null;
    if (closeCode !== undefined) {
        code = Math.trunc(+closeCode);
        if (!(code >= 0 && code <= 65535)) throw new TypeError('closeCode is outside the range of unsigned short.');
    }
    const text = reason === undefined ? '' : usv(reason);
    if (!sendable(code)) {
        throw new Domx(`The close code must be 1000 or in the range 3000 to 4999; ${code} is neither.`, 'InvalidAccessError');
    }
    if (utf8Length(text) > 123) throw new Domx('The close reason must not exceed 123 bytes.', 'SyntaxError');
    return { code: code === null && text !== '' ? 1000 : code, reason: text };
}

class WebSocketError extends Domx {
    constructor(message = '', init = {}) {
        super(usv(message), 'WebSocketError');
        errors.set(this, closeInfo(init));
    }
    get closeCode() { return slot(errors, this).code; }
    get reason() { return slot(errors, this).reason; }
}
// The error of a connection that ended, whose code need not be one script may send.
function ended(message, code, reason) {
    const e = new WebSocketError(message);
    errors.set(e, { code, reason });
    return e;
}

function deferred() {
    const d = {};
    d.promise = new Promise((resolve, reject) => { d.resolve = resolve; d.reject = reject; });
    then(d.promise, undefined, () => {});
    return d;
}
// Ends a stream that never opened.
function fail(s, error) {
    s.state = 'closed';
    s.settle();
    if (s.socket) N.abort(s.socket);
    s.opened.reject(error);
    s.closed.reject(error);
}
function close(s, { code, reason }) {
    if (s.state !== 'open') return;
    s.state = 'closing';
    N.close(s.socket, code, reason);
}
const sendable = code => code === null || code === 1000 || (code >= 3000 && code <= 4999);
// Closing one of the two streams closes the socket, with what a WebSocketError says.
const closeFor = (s, reason) => {
    const info = errors.get(reason);
    close(s, info && sendable(info.code) ? info : { code: null, reason: '' });
};

function open(s, protocol, extensions) {
    s.state = 'open';
    s.settle();
    const readable = new RS({
        start(c) { s.source = c; },
        pull() { N.want(s.socket); },
        cancel(reason) { s.source = null; closeFor(s, reason); },
    });
    const writable = new WS({
        start(c) { s.sink = c; },
        write(chunk) {
            if (N.write(s.socket, chunk)) return;
            s.unsent = deferred();
            return s.unsent.promise;
        },
        close() {
            s.sink = null;
            closeFor(s);
            return s.closed.promise;
        },
        abort(reason) { s.sink = null; closeFor(s, reason); },
    });
    s.opened.resolve({ extensions, protocol, readable, writable });
}
function end(s, code, reason, clean) {
    if (s.state === 'connecting') return fail(s, ended('The WebSocket connection could not be established.', null, ''));
    s.state = 'closed';
    const { source, sink, unsent } = s;
    s.source = s.sink = s.unsent = null;
    const gone = new Domx('The WebSocket is closed.', 'InvalidStateError');
    if (clean && !unsent) {
        source?.close();
        sink?.error(gone);
        return s.closed.resolve({ closeCode: code, reason });
    }
    const error = ended('The WebSocket connection did not close cleanly.', code, reason);
    source?.error(error);
    // What was being written tells why the stream errored.
    if (unsent) unsent.reject(gone); else sink?.error(error);
    s.closed.reject(error);
}
function notify(s, kind, a, b, c) {
    switch (kind) {
    case 'open': return open(s, a, b);
    case 'message': return s.source?.enqueue(typeof a === 'string' ? a : new Bytes(a));
    case 'sent': {
        const { unsent } = s;
        s.unsent = null;
        return unsent?.resolve();
    }
    case 'closed': return end(s, a, b, c);
    }
}

class WebSocketStream {
    constructor(url, options = {}) {
        if (arguments.length === 0) throw new TypeError("Failed to construct 'WebSocketStream': 1 argument required, but only 0 present.");
        const raw = usv(url);
        const { protocols, signal } = dictionary(options);
        const list = [];
        if (protocols !== undefined) {
            if (protocols === null || typeof protocols !== 'object' && typeof protocols !== 'function') throw new TypeError('protocols is not a sequence.');
            for (const p of protocols) list.push(usv(p));
        }
        const stopped = signal !== undefined && aborted(signal);
        const s = { state: 'connecting', opened: deferred(), closed: deferred(), settle() {} };
        [s.socket, s.url] = N.open(raw, list, stopped ? null : (kind, a, b, c) => notify(s, kind, a, b, c));
        slots.set(this, s);
        if (stopped) return fail(s, reasonOf(signal)), this;
        if (signal !== undefined) {
            const stop = () => fail(s, reasonOf(signal));
            listen(signal, 'abort', stop);
            s.settle = () => unlisten(signal, 'abort', stop);
        }
    }
    get url() { return slot(slots, this).url; }
    get opened() { return slot(slots, this).opened.promise; }
    get closed() { return slot(slots, this).closed.promise; }
    close(info = {}) {
        const s = slot(slots, this), checked = closeInfo(info);
        if (s.state === 'connecting') fail(s, ended('The WebSocket was closed before it was established.', null, ''));
        else close(s, checked);
    }
}

for (const [name, c, members] of [['WebSocketStream', WebSocketStream, ['url', 'opened', 'closed', 'close']],
    ['WebSocketError', WebSocketError, ['closeCode', 'reason']]]) {
    for (const key of members) Object.defineProperty(c.prototype, key, { enumerable: true });
    Object.defineProperty(c.prototype, Symbol.toStringTag, { value: name, configurable: true });
    // What the page put in the other's place stays.
    if (Object.getOwnPropertyDescriptor(globalThis, name)?.get) {
        Object.defineProperty(globalThis, name, { value: c, writable: true, configurable: true, enumerable: false });
    }
}
})()"#;

/// What a poll has for the script of a socket.
enum Notice {
    /// What it wrote last fits the send buffer.
    Sent,
    Event(WsEvent),
}
impl JsWebSocket {
    fn next_notice(&mut self) -> Option<Notice> {
        if let Some(event) = self.next_event() {
            return Some(Notice::Event(event));
        }
        if !self.stream.as_ref().is_some_and(|s| s.writing) || !self.has_room() {
            return None;
        }
        self.stream.as_mut()?.writing = false;
        Some(Notice::Sent)
    }
}
/// Calls the script of the stream over socket `id`.
fn notify_stream(cx: &mut JsContext, id: u64, notice: Notice) -> JsResult<()> {
    let mark = cx.root_mark();
    let Some((notify, args)) = with_host(cx, |vm, h| {
        let ws = h.websockets.get_mut(&id).unwrap();
        let Some(notify) = ws.stream.as_ref().map(|s| JsValue::from_obj(s.notify)) else { return Ok(None) };
        let args = match notice {
            Notice::Sent => vec![vm.new_string("sent")],
            Notice::Event(WsEvent::Open { protocol, extensions, set_cookies }) => {
                for cookie in set_cookies {
                    h.worker.set_cookie_from_ws(&ws.http_url, &ws.top_origin, &cookie);
                }
                if ws.ready_state != ReadyState::Connecting { return Ok(None); }
                ws.ready_state = ReadyState::Open;
                vec![vm.new_string("open"), vm.new_string(&protocol), vm.new_string(&extensions)]
            }
            Notice::Event(WsEvent::Message(message)) => {
                let data = incoming(vm, h, message, true)?;
                vec![vm.new_string("message"), data]
            }
            // `Closed` follows, and settles the promises.
            Notice::Event(WsEvent::Error(_)) => return Ok(None),
            Notice::Event(WsEvent::Closed { code, reason, was_clean }) => {
                ws.abort();
                vec![vm.new_string("closed"), JsValue::from_i32(code.into()), vm.new_string(&reason), JsValue::from_bool(was_clean)]
            }
        };
        Ok(Some((notify, args)))
    })? else { return Ok(()) };
    for value in args.iter().chain([&notify]) {
        cx.root(*value);
    }
    let called = cx.call(notify, JsValue::UNDEFINED, &args);
    cx.root_reset(mark);
    called.map(|_| ())
}

impl PageSession {
    pub(crate) fn poll_websockets(&mut self, events: &mut Events) {
        let doc = self.document;
        let sockets: Vec<_> = self.host.websockets.iter()
            .filter_map(|(&id, s)| (s.conn.is_some() || !s.failed.is_empty()).then_some(id)).collect();
        for id in sockets {
            // Snapshot this turn's work. A busy peer yields to timers and rendering.
            for index in 0..32 {
                let Some(owner) = self.host.websockets.get(&id).map(|ws| ws.owner) else { break };
                if !self.host.frame_task_live(owner) {
                    self.host.websockets.get_mut(&id).unwrap().abort();
                    break;
                }
                let Some(notice) = self.host.websockets.get_mut(&id).unwrap().next_notice() else { break };
                let stream = self.host.websockets[&id].stream.is_some();
                if !self.run_js_task(events, |cx| crate::frames::with_frame(cx, owner.frame.map(Some), |cx| {
                    let event = match notice {
                        Notice::Event(event) if !stream => event,
                        notice => return notify_stream(cx, id, notice),
                    };
                    let pair = with_host(cx, |vm, h| {
                        let ws = h.websockets.get_mut(&id).unwrap();
                        let target = JsValue::from_obj(ws.obj);
                        let (kind, class) = match &event {
                            WsEvent::Open { protocol, extensions, set_cookies } => {
                                for cookie in set_cookies {
                                    h.worker.set_cookie_from_ws(&ws.http_url, &ws.top_origin, cookie);
                                }
                                if ws.ready_state != ReadyState::Connecting { return Ok(None); }
                                ws.protocol = protocol.clone();
                                ws.extensions = extensions.clone();
                                ws.ready_state = ReadyState::Open;
                                ("open", "Event")
                            }
                            WsEvent::Message(_) if ws.ready_state != ReadyState::Open => return Ok(None),
                            WsEvent::Message(_) => ("message", "MessageEvent"),
                            WsEvent::Error(_) => {
                                ws.ready_state = ReadyState::Closed;
                                ("error", "Event")
                            }
                            WsEvent::Closed { .. } => {
                                ws.abort();
                                ("close", "CloseEvent")
                            }
                        };
                        let origin = ws.origin.clone();
                        let arraybuffer = ws.binary_type_arraybuffer;
                        let mut live = LiveEvent::new(kind, false, false, JsValue::NULL);
                        if let WsEvent::Closed { code, reason, was_clean } = &event {
                            live.close = Some(Box::new(CloseFields { was_clean: *was_clean, code: *code, reason: reason.clone() }));
                        }
                        let (_, ev) = h.new_event(vm, class, live);
                        let obj = ev.as_obj().unwrap();
                        if let WsEvent::Message(msg) = event {
                            let data = incoming(vm, h, msg, arraybuffer)?;
                            field(vm, obj, "data", data);
                            let v = vm.new_string(&origin);
                            field(vm, obj, "origin", v);
                            let empty = vm.new_string("");
                            field(vm, obj, "lastEventId", empty);
                            field(vm, obj, "source", JsValue::NULL);
                            let ports = vm.new_array(vec![]);
                            field(vm, obj, "ports", JsValue::from_obj(ports));
                        }
                        Ok(Some((target, ev)))
                    })?;
                    if let Some((target, ev)) = pair {
                        dispatch(cx, target, ev)?;
                    }
                    Ok(())
                })) { return; }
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
