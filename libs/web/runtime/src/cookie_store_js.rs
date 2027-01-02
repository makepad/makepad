#![forbid(unsafe_code)]
//! The Cookie Store API: `cookieStore`, `CookieStore`, `CookieStoreManager` and `CookieChangeEvent`.
//!
//! The interfaces are script over a few natives that read and write the cookie jar for the creation
//! URL of the window's document (as `document.cookie` does, so HttpOnly cookies stay out of reach).
//! Every secure window has interfaces and a store of its own; a service worker too.
//! A change event is made by comparing the jar's script-visible cookies with the last snapshot:
//! each time the page touches the store or `document.cookie`, and once a turn when another
//! window, tab or worker of the profile or an answer from the network may have changed the jar
//! (`ProfileSignals`).

use crate::frame_proxy::{current_frame_realm, resolve_window_ctx};
use crate::js_host::{arg, method, with_host, WebHost};
use crate::session::{Events, PageSession};
use crate::worker_scope::eval_builtin_classic;
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId, RealmId};
use makepad_web_dom::NodeId;
use makepad_web_net::{Origin, Url};
use std::sync::atomic::Ordering;

/// The stores of the page's windows that compare the jar with what they last saw.
#[derive(Default)]
pub(crate) struct CookieWatch {
    /// The profile's count of changes at the last comparison.
    seen: u64,
    /// The document of each store and the function that compares.
    checks: Vec<(NodeId, ObjId)>,
    /// The room for the stores of one poll, kept between polls.
    polled: Vec<(NodeId, ObjId)>,
}

impl CookieWatch {
    pub(crate) fn active_checks<'a>(&'a self, h: &'a WebHost) -> impl Iterator<Item = ObjId> + 'a {
        self.checks.iter().filter(|&&(doc, _)| h.is_active_doc(doc)).map(|&(_, check)| check)
    }

    pub(crate) fn forget_docs(&mut self, freed: impl Fn(NodeId) -> bool) { self.checks.retain(|&(doc, _)| !freed(doc)); }
}

impl PageSession {
    /// Has every store compare its cookies, once one may have changed.
    pub(crate) fn poll_cookie_changes(&mut self, events: &mut Events) {
        let now = self.host.worker.signals().cookies.load(Ordering::Acquire);
        if std::mem::replace(&mut self.host.cookie_watch.seen, now) == now { return; }
        let mut checks = std::mem::take(&mut self.host.cookie_watch.checks);
        checks.retain(|&(doc, _)| self.host.is_active_doc(doc));
        // A listener may add and remove stores, so the poll goes by the list as it is now.
        let mut polled = std::mem::take(&mut self.host.cookie_watch.polled);
        polled.extend_from_slice(&checks);
        self.host.cookie_watch.checks = checks;
        for &entry in &polled {
            let (doc, check) = entry;
            // An earlier listener may have removed the frame.
            if !self.host.is_active_doc(doc) || !self.host.cookie_watch.checks.contains(&entry) { continue; }
            if !self.run_task_in(doc, events, |cx| cx.call(JsValue::from_obj(check), JsValue::UNDEFINED, &[]).map(|_| ())) { break; }
        }
        polled.clear();
        self.host.cookie_watch.polled = polled;
    }
}

/// The document of the current realm.
fn own_doc(vm: &Vm, h: &WebHost) -> NodeId { crate::frames_nav::realm_doc(vm, h).unwrap_or(h.page.doc) }

/// The origin of the top-level document `doc` is shown in: the page's or a window's it opened.
pub(crate) fn top_origin(h: &WebHost, mut doc: NodeId) -> Origin {
    while doc != h.page.doc {
        let Some(&frame) = h.frames.by_doc.get(&doc).filter(|frame| !h.frames.popups.contains_key(frame)) else { break };
        doc = h.owner_document(frame);
    }
    h.document_origin(doc)
}

/// The URL the store of the current realm reads and writes cookies for, if cookies apply to it.
fn cookie_url(vm: &Vm, h: &WebHost) -> Option<Url> {
    h.frames.creation_urls.get(&vm.current_realm()).filter(|u| matches!(u.scheme(), "http" | "https")).cloned()
}

/// Notes the creation URL of the document that the window of `iframe` shows now; an `about:`
/// document has its creator's. `pushState` changes `location` only.
pub(crate) fn note_document(h: &mut WebHost, realm: RealmId, iframe: NodeId) {
    let url = &h.frames.by_iframe[&iframe].url;
    let url = if url.scheme() != "about" { Some(url.clone()) } else {
        let creator = match h.frames.popups.get(&iframe) {
            Some(popup) => popup.opener,
            None => h.frames.frame_of_doc(h.page.dom.composed_root(iframe)),
        };
        let creator = creator.map_or(Some(RealmId(0)), |frame| h.frames.by_iframe.get(&frame)?.js.map(|js| js.realm_id));
        creator.and_then(|realm| h.frames.creation_urls.get(&realm)).cloned()
    };
    match url {
        Some(url) => { h.frames.creation_urls.insert(realm, url); }
        None => { h.frames.creation_urls.remove(&realm); }
    }
}

/// For the page's own window or a service worker; dedicated and shared workers have no store.
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    h.frames.creation_urls.insert(RealmId(0), h.page.url.clone());
    h.cookie_watch = CookieWatch { seen: h.worker.signals().cookies.load(Ordering::Acquire), ..Default::default() };
    if h.config.worker_scope.is_some() || !crate::locks_js::secure_context(h) { return; }
    define(&mut JsContext::new(vm, Some(h))).expect("install CookieStore bindings");
}

/// Defines the interfaces and the store on the global object of the current realm.
pub(crate) fn define(cx: &mut JsContext<'_>) -> JsResult<()> {
    let vm = &mut *cx.vm;
    let native = vm.new_object();
    let global = vm.global;
    crate::js_host::field(vm, global, "__cookieStoreNative", JsValue::from_obj(native));
    method(vm, native, "url", 0, |cx, _, _| with_host(cx, |vm, h| {
        let url = h.frames.creation_urls.get(&vm.current_realm()).map(Url::to_string).unwrap_or_default();
        Ok(vm.new_string(&url))
    }));
    method(vm, native, "read", 0, |cx, _, _| with_host(cx, |vm, h| {
        let cookies = cookie_url(vm, h).map(|u| h.worker.document_cookie(&u, &top_origin(h, own_doc(vm, h)))).unwrap_or_default();
        Ok(vm.new_string(&cookies))
    }));
    // Four texts a cookie, between characters no cookie has.
    method(vm, native, "cookies", 0, |cx, _, _| with_host(cx, |vm, h| {
        let cookies = cookie_url(vm, h).map(|u| h.worker.script_cookies(&u, &top_origin(h, own_doc(vm, h)))).unwrap_or_default();
        let texts: Vec<String> = cookies.into_iter().flat_map(|c| [c.key, c.name, c.value, c.attributes]).collect();
        Ok(vm.new_string(&texts.join("\u{1}")))
    }));
    method(vm, native, "watch", 1, |cx, _, a| with_host(cx, |vm, h| {
        let entry = (own_doc(vm, h), arg(a, 0).as_obj().expect("the function that compares"));
        h.cookie_watch.checks.push(entry);
        if let Some(wake) = &h.config.wake { h.worker.signals().watch(wake); }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, native, "write", 1, |cx, _, a| {
        let field = cx.to_string(arg(a, 0))?;
        with_host(cx, |vm, h| Ok(JsValue::from_bool(cookie_url(vm, h).is_some_and(|url| {
            h.worker.set_document_cookie(&url, &top_origin(h, own_doc(vm, h)), &field)
        }))))
    });
    method(vm, native, "opaque", 0, |cx, _, _| with_host(cx, |vm, h| {
        Ok(JsValue::from_bool(matches!(h.document_origin(own_doc(vm, h)), Origin::Opaque(_))))
    }));
    method(vm, native, "isWindow", 1, |cx, _, a| with_host(cx, |vm, h| {
        let own = current_frame_realm(vm, h).map(|realm| realm.iframe);
        Ok(JsValue::from_bool(resolve_window_ctx(vm, h, arg(a, 0)) == Some(own)))
    }));
    eval_builtin_classic(cx, BINDINGS, "CookieStore")
}

const BINDINGS: &str = r#"(() => {
'use strict';
const N = globalThis.__cookieStoreNative;
delete globalThis.__cookieStoreNative;
const setTimer = globalThis.setTimeout;
const addListener = EventTarget.prototype.addEventListener;
const dispatch = EventTarget.prototype.dispatchEvent;
const slots = new WeakMap();
const KEY = {};
const slot = o => {
    const s = typeof o === 'object' && o !== null ? slots.get(o) : undefined;
    if (!s) throw new TypeError('Illegal invocation');
    return s;
};
const illegal = () => { throw new TypeError('Illegal constructor'); };
function usv(v) {
    const s = String(v);
    if (!/[\ud800-\udfff]/.test(s)) return s;
    let out = '';
    for (let i = 0; i < s.length; i++) {
        const c = s.charCodeAt(i);
        if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length) {
            const d = s.charCodeAt(i + 1);
            if (d >= 0xdc00 && d <= 0xdfff) { out += s[i] + s[i + 1]; i++; continue; }
        }
        out += c >= 0xd800 && c <= 0xdfff ? '�' : s[i];
    }
    return out;
}
function dict(v, what) {
    if (v === undefined || v === null) return {};
    if (typeof v !== 'object' && typeof v !== 'function') throw new TypeError(`${what} is not a dictionary.`);
    return v;
}
function utf8Len(s) {
    let n = 0;
    for (const ch of s) { const cp = ch.codePointAt(0); n += cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4; }
    return n;
}
const trim = s => s.replace(/^[\t ]+|[\t ]+$/g, '');
const badChar = s => /[\u0000-\u0008\u000a-\u001f\u007f;]/.test(s);
const prefixed = (s, p) => s.slice(0, p.length).toLowerCase() === p;
function guard() {
    if (N.opaque()) throw new DOMException('The document origin is opaque.', 'SecurityError');
}
function parse(header) {
    const out = [];
    if (!header) return out;
    for (const part of header.split('; ')) {
        const eq = part.indexOf('=');
        out.push(eq < 0 ? { name: '', value: part } : { name: part.slice(0, eq), value: part.slice(eq + 1) });
    }
    return out;
}
function checkUrl(u) {
    let parsed, base;
    try { base = new URL(N.url()); parsed = new URL(usv(u), base); } catch (e) { throw new TypeError('Invalid url.'); }
    if (parsed.origin !== base.origin) throw new TypeError('The url must have the document origin.');
    parsed.hash = '';
    base.hash = '';
    if (parsed.href !== base.href) throw new TypeError('The url must be the document URL.');
}
function query(name, url) {
    if (url !== undefined) checkUrl(url);
    const all = parse(N.read());
    return name === undefined ? all : all.filter(c => c.name === name);
}
function item(c) { return { name: c.name, value: c.value }; }
function snapshot() {
    const m = new Map(), texts = N.cookies();
    if (!texts) return m;
    const list = texts.split('\u0001');
    for (let i = 0; i < list.length; i += 4) m.set(list[i], { name: list[i + 1], value: list[i + 2], attributes: list[i + 3] });
    return m;
}
function name_options(args, what) {
    if (args.length > 0 && args[0] !== undefined && args[0] !== null && typeof args[0] !== 'object' && typeof args[0] !== 'function') {
        return { name: trim(usv(args[0])) };
    }
    const o = dict(args[0], what);
    const r = {};
    if (o.name !== undefined) r.name = trim(usv(o.name));
    if (o.url !== undefined) r.url = usv(o.url);
    return r;
}
function cookieAttributes(o) {
    const domain = o.domain === undefined || o.domain === null ? null : usv(o.domain);
    let path = o.path === undefined ? '/' : usv(o.path);
    const base = new URL(N.url());
    if (path === '') path = base.pathname.slice(0, base.pathname.lastIndexOf('/')) || '/';
    return { domain, path, host: base.hostname };
}
function validateScope(name, a) {
    if (a.domain !== null) {
        if (prefixed(name, '__host-')) throw new TypeError('A __Host- cookie cannot have a domain.');
        if (a.domain[0] === '.') throw new TypeError('The domain cannot start with ".".');
        if (a.domain.length > 0 && utf8Len(a.domain) > 1024) throw new TypeError('The domain is too long.');
        let d = a.domain.toLowerCase();
        try { d = new URL('https://' + d).hostname; } catch (e) { throw new TypeError('The domain is not valid.'); }
        if (d !== a.host && !a.host.endsWith('.' + d)) throw new TypeError('The domain does not match the document host.');
    }
    if (a.path[0] !== '/') throw new TypeError('The path must start with "/".');
    if (utf8Len(a.path) > 1024) throw new TypeError('The path is too long.');
    if (prefixed(name, '__host-') && a.path !== '/') throw new TypeError('A __Host- cookie must have the path "/".');
}
function attributeString(a, partitioned) {
    let s = '; Secure; Path=' + a.path;
    if (a.domain !== null) s += '; Domain=' + a.domain;
    if (partitioned) s += '; Partitioned';
    return s;
}
function pair(name, value) { return name === '' ? value : name + '=' + value; }

const states = new Set();
let wrapped = false;
function afterWrite() { for (const st of states) check(st, false); }
function wrapDocumentCookie() {
    if (wrapped) return;
    wrapped = true;
    const desc = Object.getOwnPropertyDescriptor(Document.prototype, 'cookie');
    if (!desc || !desc.set) return;
    const orig = desc.set;
    const set = Object.getOwnPropertyDescriptor({ set cookie(v) { orig.call(this, v); afterWrite(); } }, 'cookie').set;
    Object.defineProperty(Document.prototype, 'cookie', { get: desc.get, set, enumerable: desc.enumerable, configurable: desc.configurable });
}
function check(st, sync) {
    if (sync) flush(st);
    const now = snapshot(), changed = [], deleted = [];
    for (const [k, c] of now) { const before = st.known.get(k); if (!before || before.value !== c.value || before.attributes !== c.attributes) changed.push(item(c)); }
    for (const [k, c] of st.known) if (!now.has(k)) deleted.push({ name: c.name });
    st.known = now;
    if (!changed.length && !deleted.length) return;
    st.queue.push({ changed, deleted });
    if (sync) flush(st); else setTimer.call(globalThis, () => flush(st), 0);
}
function flush(st) {
    const q = st.queue; st.queue = [];
    for (const { changed, deleted } of q) dispatch.call(st.store, new CookieChangeEvent('change', { changed, deleted }));
}

function listOf(v, what) {
    if (v === undefined) return Object.freeze([]);
    if (typeof v !== 'object' && typeof v !== 'function' || v === null || typeof v[Symbol.iterator] !== 'function') {
        throw new TypeError(`${what} is not a sequence.`);
    }
    const out = [];
    for (const e of v) {
        const d = dict(e, 'The cookie list item');
        if (e === undefined || e === null) { out.push({}); continue; }
        const o = {};
        if (d.name !== undefined) o.name = usv(d.name);
        if (d.value !== undefined) o.value = usv(d.value);
        out.push(o);
    }
    return Object.freeze(out);
}

class CookieChangeEvent extends Event {
    constructor(type, init = {}) {
        super(type, init);
        const d = dict(init, 'The event init');
        slots.set(this, { changed: listOf(d.changed, 'changed'), deleted: listOf(d.deleted, 'deleted') });
    }
    get changed() { return slot(this).changed; }
    get deleted() { return slot(this).deleted; }
}

class CookieStore extends EventTarget {
    constructor(k) {
        if (k !== KEY) illegal();
        super();
        const st = { store: this, known: snapshot(), queue: [], handler: null, hooked: false };
        slots.set(this, st);
        states.add(st);
        N.watch(() => check(st, true));
        wrapDocumentCookie();
    }
    get onchange() { return slot(this).handler; }
    set onchange(v) {
        const st = slot(this);
        st.handler = typeof v === 'function' ? v : null;
        if (st.handler && !st.hooked) {
            st.hooked = true;
            addListener.call(this, 'change', e => { const f = st.handler; if (f) f.call(this, e); });
        }
    }
    async get(...args) {
        const st = slot(this);
        guard();
        const o = name_options(args, 'The options');
        if (o.name === undefined && o.url === undefined) throw new TypeError('The name or url is required.');
        check(st, true);
        const hit = query(o.name, o.url)[0];
        return hit ? item(hit) : null;
    }
    async getAll(...args) {
        const st = slot(this);
        guard();
        const o = name_options(args, 'The options');
        check(st, true);
        return query(o.name, o.url).map(item);
    }
    async set(...args) {
        const st = slot(this);
        guard();
        let o;
        if (args.length >= 2) o = { name: args[0], value: args[1] };
        else {
            if (args.length === 0 || args[0] === null || args[0] === undefined || (typeof args[0] !== 'object' && typeof args[0] !== 'function')) {
                throw new TypeError('The cookie init is not a dictionary.');
            }
            o = args[0];
        }
        if (o.name === undefined) throw new TypeError('The name is required.');
        if (o.value === undefined) throw new TypeError('The value is required.');
        const name = trim(usv(o.name)), value = trim(usv(o.value));
        let expires = null;
        if (o.expires !== undefined && o.expires !== null) expires = Number(o.expires);
        const a = cookieAttributes(o);
        const partitioned = !!o.partitioned;
        let maxAge = null;
        if (o.maxAge !== undefined && o.maxAge !== null) maxAge = Math.trunc(Number(o.maxAge));
        const sameSite = o.sameSite === undefined ? 'strict' : String(o.sameSite);
        if (!['strict', 'lax', 'none'].includes(sameSite)) throw new TypeError('The sameSite value is not valid.');
        if (badChar(name) || badChar(value)) throw new TypeError('The name or value has an invalid character.');
        if (name === '' && value === '') throw new TypeError('The name and value are both empty.');
        if (name === '' && value.includes('=')) throw new TypeError('A nameless cookie value cannot contain "=".');
        const lowered = (name === '' ? value : name).toLowerCase();
        if (lowered.startsWith('__http-') || lowered.startsWith('__host-http-')) throw new TypeError('The cookie name prefix is reserved.');
        if (name === '' && (lowered.startsWith('__host-') || lowered.startsWith('__secure-'))) throw new TypeError('A nameless cookie cannot have a special prefix.');
        if (utf8Len(name) + utf8Len(value) > 4096) throw new TypeError('The cookie is too large.');
        validateScope(name, a);
        if (expires !== null && maxAge !== null) throw new TypeError('expires and maxAge cannot both be set.');
        let field = pair(name, value) + attributeString(a, partitioned);
        field += '; SameSite=' + sameSite[0].toUpperCase() + sameSite.slice(1);
        if (expires !== null && Number.isFinite(expires)) field += '; Expires=' + new Date(expires).toUTCString();
        if (maxAge !== null) field += '; Max-Age=' + maxAge;
        check(st, true);
        if (!N.write(field)) throw new TypeError('The cookie could not be stored.');
        check(st, true);
    }
    async delete(...args) {
        const st = slot(this);
        guard();
        let o;
        if (args.length > 0 && args[0] !== undefined && args[0] !== null && typeof args[0] !== 'object' && typeof args[0] !== 'function') {
            o = { name: args[0] };
        } else {
            o = args[0];
            if (o === undefined || o === null || typeof o !== 'object' && typeof o !== 'function') throw new TypeError('The delete options are not a dictionary.');
            if (o.name === undefined) throw new TypeError('The name is required.');
        }
        const name = trim(usv(o.name));
        const a = cookieAttributes(o);
        validateScope(name, a);
        if (badChar(name)) throw new TypeError('The name has an invalid character.');
        check(st, true);
        let target = pair(name, '');
        if (name === '') {
            const hit = query('')[0];
            if (!hit) return;
            target = '=' + hit.value;
        }
        N.write(target + attributeString(a, !!o.partitioned) + '; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0');
        check(st, true);
    }
}

class CookieStoreManager {
    constructor() { illegal(); }
    async subscribe(subscriptions) { return manage(this, subscriptions, true); }
    async getSubscriptions() { return slot(this).list.map(s => Object.assign({}, s)); }
    async unsubscribe(subscriptions) { return manage(this, subscriptions, false); }
}
function manage(self, subscriptions, add) {
    const st = slot(self);
    if (subscriptions === null || typeof subscriptions !== 'object' || typeof subscriptions[Symbol.iterator] !== 'function') {
        throw new TypeError('The subscriptions are not a sequence.');
    }
    const norm = [];
    for (const e of subscriptions) {
        const d = dict(e, 'The subscription');
        const s = {};
        if (d.name !== undefined) s.name = usv(d.name);
        let url;
        try { url = d.url === undefined ? new URL(st.scope) : new URL(usv(d.url), N.url()); } catch (err) { throw new TypeError('Invalid url.'); }
        if (!url.href.startsWith(st.scope)) throw new TypeError('The url is outside the registration scope.');
        s.url = url.href;
        norm.push(s);
    }
    for (const s of norm) {
        const at = st.list.findIndex(x => x.name === s.name && x.url === s.url);
        if (add && at < 0) st.list.push(s);
        if (!add && at >= 0) st.list.splice(at, 1);
    }
}

const interfaces = [[CookieStore, 'CookieStore'], [CookieStoreManager, 'CookieStoreManager'], [CookieChangeEvent, 'CookieChangeEvent']];
for (const [C, name] of interfaces) {
    for (const k of Reflect.ownKeys(C.prototype)) {
        if (k !== 'constructor') Object.defineProperty(C.prototype, k, { enumerable: true });
    }
    Object.defineProperty(C.prototype, Symbol.toStringTag, { value: name, configurable: true });
    Object.defineProperty(globalThis, name, { value: C, writable: true, configurable: true });
}
for (const [C, n] of [[CookieStore, 0], [CookieStoreManager, 0]]) Object.defineProperty(C, 'length', { value: n });
for (const [m, n] of [['get', 0], ['getAll', 0], ['set', 1], ['delete', 1]]) {
    Object.defineProperty(CookieStore.prototype[m], 'length', { value: n });
}
Object.defineProperty(CookieStoreManager.prototype.subscribe, 'length', { value: 1 });
Object.defineProperty(CookieStoreManager.prototype.unsubscribe, 'length', { value: 1 });

let store;
Object.defineProperty(globalThis, 'cookieStore', {
    get: Object.getOwnPropertyDescriptor({ get cookieStore() {
        if (this !== undefined && this !== null && this !== globalThis && !N.isWindow(this)) throw new TypeError('Illegal invocation');
        return store || (store = new CookieStore(KEY));
    } }, 'cookieStore').get,
    enumerable: true, configurable: true,
});

if (typeof ServiceWorkerRegistration === 'function') {
    const managers = new WeakMap();
    Object.defineProperty(ServiceWorkerRegistration.prototype, 'cookies', {
        get: Object.getOwnPropertyDescriptor({ get cookies() {
            if (typeof this !== 'object' || this === null || typeof this.scope !== 'string') throw new TypeError('Illegal invocation');
            let m = managers.get(this);
            if (!m) {
                m = Object.create(CookieStoreManager.prototype);
                slots.set(m, { scope: this.scope, list: [] });
                managers.set(this, m);
            }
            return m;
        } }, 'cookies').get,
        enumerable: true, configurable: true,
    });
}
})();
"#;

#[test]
fn polls_of_the_cookie_stores_reuse_their_room() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), makepad_web_net::MockTransport::default());
    let html = "<script>var ran = [];</script>".into();
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    let doc = page.host.page.doc;
    let check = |page: &mut PageSession, source: &str| page.js.as_mut().unwrap()
        .eval_with_host(source, "test", &mut page.host).unwrap().as_obj().unwrap();
    let checks = ["a", "b"].map(|name| (doc, check(&mut page, &format!("globalThis.{name} = () => {{ ran.push('{name}'); }}"))));
    let poll = |page: &mut PageSession, stores: &[(NodeId, ObjId)]| {
        page.host.cookie_watch.checks = stores.to_vec();
        page.host.cookie_watch.seen = u64::MAX;
        page.poll_cookie_changes(&mut Vec::new());
        assert_eq!(page.host.cookie_watch.checks, stores, "a poll keeps the stores of active documents");
        (page.host.cookie_watch.polled.as_ptr(), page.host.cookie_watch.polled.capacity())
    };
    let room = poll(&mut page, &checks);
    assert_eq!(poll(&mut page, &checks), room, "the next poll allocates no list");
    assert_eq!(poll(&mut page, &checks[1..]), room);
    let ran = page.js.as_mut().unwrap().eval_with_host("ran.join() === 'a,b,a,b,b'", "test", &mut page.host).unwrap();
    assert_eq!(ran, JsValue::TRUE);
}

#[test]
fn a_poll_of_the_cookie_stores_skips_those_a_listener_removes_or_adds() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let mut page = PageSession::with_transport(Size::new(400., 300.), Default::default(), makepad_web_net::MockTransport::default());
    let html = "<body><iframe id=later></iframe>".into();
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    let eval = |page: &mut PageSession, source: &str| page.js.as_mut().unwrap().eval_with_host(source, "test", &mut page.host).unwrap();
    let first = eval(&mut page, "globalThis.ran = []; later.contentWindow;
        globalThis.first = () => {
            ran.push('first');
            if (!later.isConnected) return;
            later.remove();
            const added = document.body.appendChild(document.createElement('iframe'));
            added.contentWindow.cookieStore.onchange = e => ran.push('added ' + e.changed[0].name);
            document.cookie = 'n=1';
        }").as_obj().unwrap();
    let removed = eval(&mut page, "globalThis.removed = () => { ran.push('removed'); }").as_obj().unwrap();
    let frame_doc = page.host.frames.by_iframe.values().next().expect("the frame").doc;
    let stores = [(page.host.page.doc, first), (frame_doc, removed)];
    page.host.cookie_watch.checks = stores.to_vec();
    page.host.cookie_watch.seen = u64::MAX;
    page.poll_cookie_changes(&mut Vec::new());
    assert_eq!(eval(&mut page, "ran.join() === 'first'"), JsValue::TRUE, "neither the removed store nor the new one runs");
    let watch = &page.host.cookie_watch;
    assert!(watch.polled.is_empty() && watch.polled.capacity() >= stores.len(), "only the room is kept");
    assert!(watch.checks.iter().any(|entry| !stores.contains(entry)), "the new store waits for the next poll");
    page.poll_cookie_changes(&mut Vec::new());
    assert_eq!(eval(&mut page, "ran.join() === 'first,first,added n'"), JsValue::TRUE);
    assert!(!page.host.cookie_watch.checks.contains(&stores[1]));
}
