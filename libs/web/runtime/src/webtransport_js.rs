//! W3C WebTransport for page script: `WebTransport`, `WebTransportBidirectionalStream`,
//! `WebTransportDatagramDuplexStream` and `WebTransportError`, over the session threads of
//! `webtransport_host.rs`.
//!
//! The interfaces are written in script (`BINDINGS`) over the realm's own `ReadableStream`,
//! `WritableStream` and `Promise`, so streams behave exactly like every other stream of the
//! page. They call a few native functions captured at install and then removed from the global.
//! A session's thread rings its doorbell port when notes arrive; its `onmessage` drains them all
//! in one turn. A live session's port is entangled and enabled, so it (and through its handler
//! the `WebTransport`) stays alive until the session ends, as the API requires.
//!
//! Every secure window and worker has interfaces of its own (`[SecureContext]`).
#![forbid(unsafe_code)]

use crate::csp::{Destination, Request};
use crate::js_host::{arg, field, method, own, host_parts, with_host, WebHost};
use crate::webtransport_host::{Cmd, Note, Target, MAX_DATAGRAM};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_net::{is_bad_port, Url};

fn sid(cx: &mut JsContext, v: JsValue) -> JsResult<u64> {
    Ok(cx.to_number(v)? as u64)
}

fn bytes(cx: &mut JsContext, v: JsValue) -> Vec<u8> {
    cx.vm.as_bytes_view(v).map(<[u8]>::to_vec).unwrap_or_default()
}

/// The longest prefix of `s` whose UTF-8 encoding fits `max` bytes, cut at a character boundary.
pub(crate) fn utf8_prefix(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `open(url, hashes)`: validates the URL against the document base and starts the session.
/// Returns `[id, doorbellPort]`; a blocked port fails the session asynchronously, as fetch does.
fn open(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let input = cx.to_string(arg(a, 0))?.to_string();
    let list = arg(a, 1).as_obj().and_then(|o| cx.vm.dense_elements(o)).cloned().unwrap_or_default();
    let hashes: Vec<[u8; 32]> =
        list.into_iter().filter_map(|v| cx.vm.as_bytes_view(v).and_then(|b| <[u8; 32]>::try_from(b).ok())).collect();
    let (vm, h) = host_parts(cx)?;
    let syntax = |vm: &mut Vm, h: &WebHost, m: String| h.dom_exception(vm, "SyntaxError", &m);
    let doc = crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc);
    let base = if doc == h.page.doc { h.page.base.clone() } else { h.document_base(doc) };
    let Ok(url) = Url::parse_with_base(&input, &base) else {
        return Err(syntax(vm, h, format!("The URL '{input}' is invalid.")));
    };
    if url.scheme() != "https" {
        return Err(syntax(vm, h, format!("The URL's scheme must be 'https'. '{}' is not allowed.", url.scheme())));
    }
    if url.fragment().is_some() {
        return Err(syntax(vm, h, "The URL contains a fragment identifier.".into()));
    }
    let Some(host) = url.host().map(|h| h.to_string()) else {
        return Err(syntax(vm, h, format!("The URL '{input}' has no host.")));
    };
    let port = url.effective_port().unwrap_or(443);
    h.settle_meta_policies(doc);
    let fail = if is_bad_port("https", port) { Some(format!("Port {port} is blocked.")) }
        else if !h.csp_allows_request(doc, &Request::new(&url, Destination::Connect), Some(vm)) {
            Some(format!("Content-Security-Policy refused the connection to '{url}'."))
        } else { None };
    let authority = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.clone(),
    };
    let path = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    let origin = h.document_origin(doc);
    let initiator = h.worker.address_space(&origin);
    let target = Target { host, port, authority, path, origin: origin.to_string(), initiator, hashes };
    let hub = h.config.port_hub.clone().ok_or_else(|| vm.type_error("Message ports unavailable"))?;
    let wake = h.config.wake.clone();
    let (id, page) = h.sub.webtransport.open(hub, wake, target, fail);
    let port = crate::messaging_js::adopt_port(vm, h, page);
    crate::messaging_js::take_ports(h, &[page]);
    Ok(JsValue::from_obj(vm.new_array(vec![JsValue::number(id as f64), port])))
}

/// `drain(id)`: every note since the last drain, as `[kind, ...fields]` rows.
fn drain(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = sid(cx, arg(a, 0))?;
    let (vm, h) = host_parts(cx)?;
    let notes = h.sub.webtransport.drain(id);
    let num = |n: u64| JsValue::number(n as f64);
    let mut rows = Vec::with_capacity(notes.len());
    for note in notes {
        let kind = |vm: &mut Vm, s: &str| vm.new_string(s);
        let row = match note {
            Note::Ready => vec![kind(vm, "ready")],
            Note::Failed(m) => vec![kind(vm, "failed"), vm.new_string(&m)],
            Note::Opened { token, stream } => vec![kind(vm, "opened"), num(token), num(stream)],
            Note::OpenFailed { token, message } => vec![kind(vm, "openfailed"), num(token), vm.new_string(&message)],
            Note::Incoming { stream, uni } => vec![kind(vm, "incoming"), num(stream), JsValue::from_bool(uni)],
            Note::Data { stream, bytes, fin } => {
                let buf = JsValue::from_obj(vm.new_array_buffer(bytes));
                vec![kind(vm, "data"), num(stream), buf, JsValue::from_bool(fin)]
            }
            Note::Reset { stream, code } => vec![kind(vm, "reset"), num(stream), num(code.into())],
            Note::Stopped { stream, code } => vec![kind(vm, "stopped"), num(stream), num(code.into())],
            Note::Datagram(bytes) => vec![kind(vm, "datagram"), JsValue::from_obj(vm.new_array_buffer(bytes))],
            Note::Closed { code, reason, clean } => {
                vec![kind(vm, "closed"), num(code.into()), vm.new_string(&reason), JsValue::from_bool(clean)]
            }
        };
        rows.push(JsValue::from_obj(vm.new_array(row)));
    }
    Ok(JsValue::from_obj(vm.new_array(rows)))
}

fn command(cx: &mut JsContext, id: u64, cmd: Cmd) -> JsResult<JsValue> {
    with_host(cx, |_, h| Ok(JsValue::from_bool(h.sub.webtransport.send(id, cmd))))
}

fn code(cx: &mut JsContext, v: JsValue) -> JsResult<u32> {
    Ok(cx.to_number(v)?.clamp(0.0, f64::from(u32::MAX)) as u32)
}

/// For the page's own window or a worker, whose creator says whether it is secure.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let secure = match &h.config.worker_scope {
        Some(scope) => scope.secure_context,
        None => own(vm, vm.global, "isSecureContext").as_bool() == Some(true),
    };
    if secure { define(&mut JsContext::new(vm, Some(h))).expect("install WebTransport bindings"); }
}

/// Defines the interfaces on the global object of the current realm.
pub(crate) fn define(cx: &mut JsContext<'_>) -> JsResult<()> {
    if with_host(cx, |_, h| Ok(h.config.wire_profile == crate::WireProfile::SafariMacOs))? { return Ok(()); }
    let vm = &mut *cx.vm;
    let native = vm.new_object();
    method(vm, native, "open", 2, open);
    method(vm, native, "drain", 1, drain);
    method(vm, native, "create", 3, |cx, _, a| {
        let id = sid(cx, arg(a, 0))?;
        let token = sid(cx, arg(a, 1))?;
        let uni = cx.vm.truthy(arg(a, 2));
        command(cx, id, Cmd::Open { token, uni })
    });
    method(vm, native, "send", 4, |cx, _, a| {
        let id = sid(cx, arg(a, 0))?;
        let stream = sid(cx, arg(a, 1))?;
        let bytes = bytes(cx, arg(a, 2));
        let fin = cx.vm.truthy(arg(a, 3));
        command(cx, id, Cmd::Send { stream, bytes, fin })
    });
    method(vm, native, "reset", 3, |cx, _, a| {
        let (id, stream, code) = (sid(cx, arg(a, 0))?, sid(cx, arg(a, 1))?, code(cx, arg(a, 2))?);
        command(cx, id, Cmd::Reset { stream, code })
    });
    method(vm, native, "stop", 3, |cx, _, a| {
        let (id, stream, code) = (sid(cx, arg(a, 0))?, sid(cx, arg(a, 1))?, code(cx, arg(a, 2))?);
        command(cx, id, Cmd::Stop { stream, code })
    });
    method(vm, native, "datagram", 2, |cx, _, a| {
        let id = sid(cx, arg(a, 0))?;
        let bytes = bytes(cx, arg(a, 1));
        command(cx, id, Cmd::Datagram(bytes))
    });
    method(vm, native, "close", 3, |cx, _, a| {
        let (id, code) = (sid(cx, arg(a, 0))?, code(cx, arg(a, 1))?);
        let reason = cx.to_string(arg(a, 2))?.to_string();
        let reason = utf8_prefix(&reason, 1024).to_owned();
        command(cx, id, Cmd::Close { code, reason })
    });
    method(vm, native, "release", 1, |cx, _, a| {
        let id = sid(cx, arg(a, 0))?;
        let (_, h) = host_parts(cx)?;
        h.sub.webtransport.release(id);
        Ok(JsValue::UNDEFINED)
    });
    field(vm, native, "maxDatagramSize", JsValue::number(MAX_DATAGRAM as f64));
    let global = vm.global;
    field(vm, global, "__webTransportNative", JsValue::from_obj(native));
    crate::worker_scope::eval_builtin_classic(cx, BINDINGS, "WebTransport")
}

const BINDINGS: &str = r#"(() => {
'use strict';
const N = globalThis.__webTransportNative;
delete globalThis.__webTransportNative;
const MAX_DATAGRAM = N.maxDatagramSize;
const Domx = DOMException, RS = ReadableStream, WS = WritableStream;
const slots = new WeakMap(), errorInfo = new WeakMap();
const slot = o => {
    const s = typeof o === 'object' && o !== null ? slots.get(o) : undefined;
    if (!s) throw new TypeError('Illegal invocation');
    return s;
};
const illegal = () => { throw new TypeError('Illegal constructor'); };
const isBuffer = v => v instanceof ArrayBuffer || ArrayBuffer.isView(v);
function enforceU32(v, what) {
    const n = Number(v);
    if (!Number.isFinite(n)) throw new TypeError(`${what} is not a finite number.`);
    const t = Math.trunc(n);
    if (t < 0 || t > 4294967295) throw new TypeError(`${what} is outside the range of unsigned long.`);
    return t;
}
function utf8Prefix(s, max) {
    let bytes = 0, out = '';
    for (const ch of s) {
        const cp = ch.codePointAt(0);
        const n = cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
        if (bytes + n > max) break;
        bytes += n;
        out += ch;
    }
    return out;
}

function WebTransportError(message = '', options = undefined) {
    if (new.target === undefined) throw new TypeError("Failed to construct 'WebTransportError': Please use the 'new' operator.");
    const o = options == null ? {} : options;
    const source = o.source === undefined ? 'stream' : String(o.source);
    if (source !== 'stream' && source !== 'session') throw new TypeError(`'${source}' is not a valid WebTransportErrorSource.`);
    const code = o.streamErrorCode == null ? null : Math.min(Math.max(Math.round(Number(o.streamErrorCode)) || 0, 0), 4294967295);
    const e = new Domx(String(message), 'WebTransportError');
    Object.setPrototypeOf(e, new.target.prototype);
    errorInfo.set(e, { source, code });
    return e;
}
WebTransportError.prototype = Object.create(Domx.prototype, {
    constructor: { value: WebTransportError, writable: true, configurable: true },
});
Object.setPrototypeOf(WebTransportError, Domx);
for (const [name, key] of [['source', 'source'], ['streamErrorCode', 'code']]) {
    Object.defineProperty(WebTransportError.prototype, name, {
        enumerable: true, configurable: true,
        get() { const i = errorInfo.get(this); if (!i) throw new TypeError('Illegal invocation'); return i[key]; },
    });
}
const sessionError = m => new WebTransportError(m, { source: 'session' });
const streamError = (m, code) => new WebTransportError(m, { source: 'stream', streamErrorCode: code });
const codeOf = r => {
    const i = r !== null && typeof r === 'object' ? errorInfo.get(r) : undefined;
    return i && i.code != null ? i.code : 0;
};
const tryDo = f => { try { f(); } catch (e) {} };

function readable(t, id) {
    let ctrl;
    const rs = new RS({
        start(c) { ctrl = c; },
        cancel(reason) {
            if (t.readers.get(id) !== ctrl) return;
            t.readers.delete(id);
            if (t.state === 'connected') N.stop(t.sid, id, codeOf(reason));
        },
    });
    t.readers.set(id, ctrl);
    return rs;
}
function writable(t, id) {
    let ctrl;
    const forget = () => { if (t.writers.get(id) === ctrl) t.writers.delete(id); };
    const ws = new WS({
        start(c) { ctrl = c; },
        write(chunk) {
            if (!isBuffer(chunk)) throw new TypeError('WebTransport streams accept only BufferSource chunks.');
            if (t.state !== 'connected') throw t.error || sessionError('The session is not connected.');
            N.send(t.sid, id, chunk, false);
        },
        close() { forget(); if (t.state === 'connected') N.send(t.sid, id, null, true); },
        abort(reason) { forget(); if (t.state === 'connected') N.reset(t.sid, id, codeOf(reason)); },
    });
    t.writers.set(id, ctrl);
    return ws;
}

class WebTransportBidirectionalStream {
    constructor() { illegal(); }
    get readable() { return slot(this).readable; }
    get writable() { return slot(this).writable; }
}
function bidi(t, id) {
    const o = Object.create(WebTransportBidirectionalStream.prototype);
    slots.set(o, { readable: readable(t, id), writable: writable(t, id) });
    return o;
}

class WebTransportDatagramDuplexStream {
    constructor() { illegal(); }
    get readable() { return slot(this).readable; }
    get writable() { return slot(this).writable; }
    get maxDatagramSize() { slot(this); return MAX_DATAGRAM; }
}
for (const name of ['incomingMaxAge', 'outgoingMaxAge', 'incomingHighWaterMark', 'outgoingHighWaterMark']) {
    const age = name.endsWith('Age');
    Object.defineProperty(WebTransportDatagramDuplexStream.prototype, name, {
        enumerable: true, configurable: true,
        get() { return slot(this)[name]; },
        set(v) {
            const s = slot(this);
            if (age && v === null) { s[name] = null; return; }
            const n = Number(v);
            if (Number.isNaN(n) || n < 0) throw new RangeError(`${name} must be a non-negative number.`);
            s[name] = age && n === 0 ? null : (age ? n : Math.max(1, n));
        },
    });
}
function datagrams(t) {
    const o = Object.create(WebTransportDatagramDuplexStream.prototype);
    const s = { incomingMaxAge: null, outgoingMaxAge: null, incomingHighWaterMark: 1, outgoingHighWaterMark: 1 };
    s.readable = new RS({ start(c) { t.dgram = c; }, cancel() { t.dgram = null; } });
    s.writable = new WS({
        async write(chunk) {
            if (!isBuffer(chunk)) throw new TypeError('Datagrams must be BufferSource chunks.');
            const view = ArrayBuffer.isView(chunk) ? new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength) : new Uint8Array(chunk);
            const copy = view.slice();
            if (t.state === 'connecting') await t.readyPromise.then(() => {}, () => {});
            if (t.state !== 'connected') throw t.error || sessionError('The session is not connected.');
            if (copy.byteLength <= MAX_DATAGRAM) N.datagram(t.sid, copy);
        },
    });
    slots.set(o, s);
    return o;
}

function cleanup(t, error, closeInfo) {
    t.state = closeInfo ? 'closed' : 'failed';
    t.error = error;
    for (const c of t.readers.values()) tryDo(() => c.error(error));
    for (const c of t.writers.values()) tryDo(() => c.error(error));
    t.readers.clear();
    t.writers.clear();
    for (const p of t.opens.values()) p.reject(error);
    t.opens.clear();
    for (const c of [t.inBidi, t.inUni, t.dgram]) if (c) tryDo(() => closeInfo ? c.close() : c.error(error));
    t.rejectReady(error);
    if (closeInfo) t.resolveClosed(closeInfo); else t.rejectClosed(error);
    N.release(t.sid);
}
function pump(t) {
    for (const n of N.drain(t.sid)) {
        if (t.state === 'closed' || t.state === 'failed') return;
        switch (n[0]) {
        case 'ready':
            t.state = 'connected';
            t.reliability = 'supports-unreliable';
            t.resolveReady(undefined);
            break;
        case 'failed': cleanup(t, sessionError(n[1]), null); break;
        case 'opened': {
            const p = t.opens.get(n[1]);
            if (p) { t.opens.delete(n[1]); p.resolve(p.uni ? writable(t, n[2]) : bidi(t, n[2])); }
            break;
        }
        case 'openfailed': {
            const p = t.opens.get(n[1]);
            if (p) { t.opens.delete(n[1]); p.reject(sessionError(n[2])); }
            break;
        }
        case 'incoming':
            if (n[2]) { if (t.inUni) tryDo(() => t.inUni.enqueue(readable(t, n[1]))); }
            else if (t.inBidi) tryDo(() => t.inBidi.enqueue(bidi(t, n[1])));
            break;
        case 'data': {
            const c = t.readers.get(n[1]);
            if (!c) break;
            if (n[2].byteLength) tryDo(() => c.enqueue(new Uint8Array(n[2])));
            if (n[3]) { t.readers.delete(n[1]); tryDo(() => c.close()); }
            break;
        }
        case 'reset': {
            const c = t.readers.get(n[1]);
            if (c) { t.readers.delete(n[1]); tryDo(() => c.error(streamError('The stream was reset by the server.', n[2]))); }
            break;
        }
        case 'stopped': {
            const c = t.writers.get(n[1]);
            if (c) { t.writers.delete(n[1]); tryDo(() => c.error(streamError('The server stopped reading the stream.', n[2]))); }
            break;
        }
        case 'datagram': if (t.dgram) tryDo(() => t.dgram.enqueue(new Uint8Array(n[1]))); break;
        case 'closed':
            if (n[3]) cleanup(t, sessionError('The session was closed by the server.'), { closeCode: n[1], reason: n[2] });
            else cleanup(t, sessionError(n[2] || 'The connection was lost.'), null);
            break;
        }
    }
}
async function openStream(t, uni) {
    if (t.state === 'connecting') await t.readyPromise.then(() => {}, () => {});
    if (t.state !== 'connected') throw new Domx('The WebTransport session is not connected.', 'InvalidStateError');
    return new Promise((resolve, reject) => {
        const token = ++t.token;
        t.opens.set(token, { uni, resolve, reject });
        N.create(t.sid, token, uni);
    });
}

const CONGESTION = ['default', 'throughput', 'low-latency'];
class WebTransport {
    constructor(url, options = undefined) {
        if (new.target === undefined) throw new TypeError("Failed to construct 'WebTransport': Please use the 'new' operator.");
        if (arguments.length < 1) throw new TypeError("Failed to construct 'WebTransport': 1 argument required, but only 0 present.");
        url = String(url);
        if (options != null && typeof options !== 'object' && typeof options !== 'function') {
            throw new TypeError("Failed to construct 'WebTransport': The provided value is not of type 'WebTransportOptions'.");
        }
        const o = options == null ? {} : options;
        const allowPooling = !!o.allowPooling;
        const cc = o.congestionControl === undefined ? 'default' : String(o.congestionControl);
        if (!CONGESTION.includes(cc)) throw new TypeError(`'${cc}' is not a valid WebTransportCongestionControl.`);
        const hashes = [];
        const list = o.serverCertificateHashes;
        if (list !== undefined) {
            if (list === null || typeof list !== 'object' || typeof list[Symbol.iterator] !== 'function') {
                throw new TypeError('serverCertificateHashes must be a sequence of WebTransportHash.');
            }
            for (const h of list) {
                if (h === null || typeof h !== 'object') throw new TypeError('A WebTransportHash must be an object.');
                const { algorithm, value } = h;
                if (value !== undefined && !isBuffer(value)) throw new TypeError('WebTransportHash.value must be a BufferSource.');
                if (algorithm === undefined || value === undefined) continue;
                if (String(algorithm).toLowerCase() === 'sha-256') hashes.push(value);
            }
        }
        if (allowPooling && hashes.length) throw new Domx('serverCertificateHashes cannot be used with allowPooling.', 'NotSupportedError');
        const [sid, port] = N.open(url, hashes);
        const t = {
            sid, port, state: 'connecting', error: null, token: 0, cc, reliability: 'pending',
            readers: new Map(), writers: new Map(), opens: new Map(), dgram: null, inBidi: null, inUni: null,
        };
        t.readyPromise = new Promise((res, rej) => { t.resolveReady = res; t.rejectReady = rej; });
        t.closedPromise = new Promise((res, rej) => { t.resolveClosed = res; t.rejectClosed = rej; });
        t.readyPromise.catch(() => {});
        t.closedPromise.catch(() => {});
        t.datagrams = datagrams(t);
        t.incomingBidi = new RS({ start(c) { t.inBidi = c; }, cancel() { t.inBidi = null; } });
        t.incomingUni = new RS({ start(c) { t.inUni = c; }, cancel() { t.inUni = null; } });
        slots.set(this, t);
        port.onmessage = () => pump(t);
    }
    get ready() { return slot(this).readyPromise; }
    get closed() { return slot(this).closedPromise; }
    get datagrams() { return slot(this).datagrams; }
    get incomingBidirectionalStreams() { return slot(this).incomingBidi; }
    get incomingUnidirectionalStreams() { return slot(this).incomingUni; }
    get reliability() { return slot(this).reliability; }
    get congestionControl() { return slot(this).cc; }
    async createBidirectionalStream(options = undefined) { return openStream(slot(this), false); }
    async createUnidirectionalStream(options = undefined) { return openStream(slot(this), true); }
    close(closeInfo = undefined) {
        const t = slot(this);
        if (t.state === 'closed' || t.state === 'failed') return;
        if (closeInfo != null && typeof closeInfo !== 'object' && typeof closeInfo !== 'function') {
            throw new TypeError("The provided value is not of type 'WebTransportCloseInfo'.");
        }
        const info = closeInfo == null ? {} : closeInfo;
        const code = info.closeCode === undefined ? 0 : enforceU32(info.closeCode, 'closeCode');
        const reason = utf8Prefix(info.reason === undefined ? '' : String(info.reason), 1024);
        N.close(t.sid, code, reason);
        if (t.state === 'connecting') {
            cleanup(t, sessionError('The session was closed before it was ready.'), null);
        } else {
            cleanup(t, new Domx('The session was closed.', 'AbortError'), { closeCode: code, reason });
        }
    }
}
const expose = (name, value) => Object.defineProperty(globalThis, name, { value, writable: true, configurable: true });
for (const [name, c] of [['WebTransport', WebTransport], ['WebTransportBidirectionalStream', WebTransportBidirectionalStream],
    ['WebTransportDatagramDuplexStream', WebTransportDatagramDuplexStream], ['WebTransportError', WebTransportError]]) {
    Object.defineProperty(c.prototype, Symbol.toStringTag, { value: name, configurable: true });
    expose(name, c);
}
})();
"#;
