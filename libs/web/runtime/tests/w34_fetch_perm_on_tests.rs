//! WebSockets over a loopback server, the state of permissions and cookies that a page's other
//! windows and the network change, what `fetchLater()` sends when, what `<link rel=preload>`
//! loads, and how the schema of an IndexedDB upgrade changes.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent, StorageGrant};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

struct Tab {
    page: PageSession,
    woken: mpsc::Receiver<()>,
}

impl Tab {
    fn new(base: &str, html: &str) -> Self { Self::with_config(base, html, RuntimeConfig::default()) }

    fn with_config(base: &str, html: &str, config: RuntimeConfig) -> Self { Self::with_transport(base, html, config, MockTransport::default()) }

    fn with_transport(base: &str, html: &str, config: RuntimeConfig, transport: impl NetTransport + 'static) -> Self {
        let (wake, woken) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..config };
        let mut page = PageSession::with_transport(Size::new(400., 300.), config, transport);
        page.handle_command(PageCommand::LoadHtml { base_url: base.into(), html: html.into() }, &mut FixedTextMeasurer);
        Self { page, woken }
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
        events.into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{source}: {value}");
                Some(value)
            }
            _ => None,
        }).expect("missing EvalResult")
    }

    /// Runs the async function body `source` to its end; what it returns as a string.
    fn run(&mut self, source: &str) -> String {
        self.eval(&format!("globalThis.out = undefined; (async () => {{ {source} }})().then(v => out = String(v), e => out = `threw ${{e?.name}}: ${{e?.message}}`); 0"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.eval("out === undefined") == "true" {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no end: {source}");
            let _ = self.woken.recv_timeout(self.page.next_wakeup().map_or(left, |due| due.min(left)));
            self.page.poll(&mut FixedTextMeasurer);
        }
        self.eval("out")
    }
}

/// Answers `GET` for each URL with a status, fields and a body.
fn routes(list: &[(&str, u16, &[(&str, &str)], &str)]) -> MockTransport {
    let mut transport = MockTransport::default();
    for &(url, status, fields, body) in list {
        let mut answer = RawHttpResponse::new(status, body);
        answer.headers.extend(fields.iter().map(|&(name, value)| (name.into(), value.into())));
        transport.insert("GET", &Url::parse(url).unwrap(), answer);
    }
    transport
}

/// Serves one connection after another with `run`.
fn server(run: impl Fn(TcpStream, &str) + Send + 'static) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming() {
            let mut s = s.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut head = String::new();
            let mut reader = BufReader::with_capacity(1, &mut s);
            while !head.ends_with("\r\n\r\n") {
                if reader.read_line(&mut head).unwrap() == 0 { break; }
            }
            let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
            let Some(key) = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")) else { continue };
            if path == "/refused" { continue; }
            let protocol = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Protocol: ")).and_then(|p| p.split(", ").next())
                .map(|p| format!("Sec-WebSocket-Protocol: {p}\r\n")).unwrap_or_default();
            // Submit the upgrade as a single buffer. A client that gave up during
            // the handshake has hung up; serve the next one.
            let reply = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n{protocol}\r\n",
                makepad_web_net::ws::accept_key(key));
            if s.write_all(reply.as_bytes()).is_err() { continue; }
            run(s, &path);
        }
    });
    format!("ws://{addr}")
}

/// A client's next frame: its opcode and payload.
fn receive(s: &mut TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 2];
    s.read_exact(&mut head)?;
    let len = match head[1] & 127 {
        126 => { let mut b = [0; 2]; s.read_exact(&mut b)?; u16::from_be_bytes(b).into() }
        127 => { let mut b = [0; 8]; s.read_exact(&mut b)?; u64::from_be_bytes(b) as usize }
        n => usize::from(n),
    };
    let mut mask = [0; 4];
    s.read_exact(&mut mask)?;
    let mut data = vec![0; len];
    s.read_exact(&mut data)?;
    data.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
    Ok((head[0] & 15, data))
}

fn send(s: &mut TcpStream, op: u8, data: &[u8]) -> std::io::Result<()> {
    let mut frame = vec![128 | op];
    match data.len() {
        n @ 0..=125 => frame.push(n as u8),
        n => { frame.push(127); frame.extend_from_slice(&(n as u64).to_be_bytes()); }
    }
    frame.extend_from_slice(data);
    s.write_all(&frame)
}

#[test]
fn websocket_streams_carry_messages_and_tell_how_the_connection_ended() {
    let url = server(|mut s, path| {
        match path {
            "/abrupt" => return,
            "/goodbye" => send(&mut s, 8, b"\x0f\xa1over").unwrap(),
            _ => {}
        }
        while let Ok((op, data)) = receive(&mut s) {
            if send(&mut s, op, &data).is_err() || op == 8 { break; }
        }
    });
    let mut tab = Tab::new("http://page.test/", "<iframe id=f></iframe>");
    tab.eval(&format!("var url = '{url}', names = async p => (await p.then(() => ({{ name: 'fulfilled' }}), e => e)).name; 0"));
    assert_eq!(tab.run(r#"
        const wss = new WebSocketStream(url + '/echo', { protocols: ['alpha', 'beta'] });
        const { readable, writable, protocol, extensions } = await wss.opened;
        const reader = readable.getReader(), writer = writable.getWriter(), got = [wss.url === url + '/echo', protocol, extensions];
        await writer.write('hé🌐');
        got.push((await reader.read()).value);
        writer.write(new Uint8Array([1, 2, 3]).subarray(1)); writer.write(new ArrayBuffer(70000));
        const bytes = (await reader.read()).value;
        got.push(bytes instanceof Uint8Array, bytes.join(), (await reader.read()).value.length);
        wss.close({ closeCode: 3456, reason: 'pizza' });
        const { closeCode, reason } = await wss.closed;
        got.push(closeCode, reason, (await reader.read()).done, await names(writer.ready));
        return got.join('|');
    "#), "true|alpha||hé🌐|true|2,3|70000|3456|pizza|true|InvalidStateError");
    // Closing either of the two streams closes the socket, with the code of a WebSocketError.
    assert_eq!(tab.run(r#"
        const got = [];
        for (const end of [i => i.writable.close(), i => i.writable.abort(new WebSocketError('', { closeCode: 3333 })),
            i => i.readable.cancel(new WebSocketError('', { reason: 'why' })), i => i.readable.cancel({ closeCode: 3333 })]) {
            const wss = new WebSocketStream(url), info = await wss.opened;
            await end(info);
            const { closeCode, reason } = await wss.closed;
            got.push(closeCode + reason);
        }
        return got.join();
    "#), "1005,3333,1000why,1005");
    assert_eq!(tab.run(r#"
        let wss = new WebSocketStream(url + '/goodbye');
        const { readable, writable } = await wss.opened, { closeCode, reason } = await wss.closed;
        const got = [closeCode + reason, (await readable.getReader().read()).done];
        wss = new WebSocketStream(url + '/abrupt');
        const info = await wss.opened, error = await wss.closed.catch(e => e);
        got.push(error instanceof WebSocketError && error instanceof DOMException, error.closeCode, error.reason);
        got.push(await info.readable.getReader().read().catch(e => e === error), await info.writable.getWriter().ready.catch(e => e === error));
        for (const start of [() => new WebSocketStream(url + '/refused'), () => { const w = new WebSocketStream(url); w.close(); return w; }]) {
            wss = start();
            got.push(await names(wss.opened), await names(wss.closed));
        }
        return got.join('|');
    "#), "4001over|true|true|1006||true|true|WebSocketError|WebSocketError|WebSocketError|WebSocketError");
    assert_eq!(tab.run(r#"
        const got = [], stop = new AbortController();
        for (const signal of [AbortSignal.abort('early'), stop.signal]) {
            const wss = new WebSocketStream(url, { signal });
            stop.abort('late');
            wss.close();
            got.push(await wss.opened.catch(e => e), await wss.closed.catch(e => e));
        }
        const thrown = f => { try { f(); return 'nothing'; } catch (e) { return e.name; } };
        for (const f of [() => new WebSocketStream(), () => new WebSocketStream('data:x'), () => new WebSocketStream(url, true),
            () => new WebSocketStream(url, { protocols: 'a' }), () => new WebSocketStream(url, { protocols: ['a', 'A'] }),
            () => new WebSocketError('', { closeCode: 1001 }), () => new WebSocketError('', { reason: '🔌'.repeat(32) }),
            () => WebSocketStream.prototype.url]) got.push(thrown(f));
        const { writable } = await new WebSocketStream(url).opened;
        got.push(await names(writable.getWriter().write(new ArrayBuffer(1, { maxByteLength: 2 }))));
        return got.join();
    "#), "early,early,late,late,TypeError,SyntaxError,TypeError,TypeError,SyntaxError,InvalidAccessError,SyntaxError,TypeError,TypeError");
    assert_eq!(tab.eval(r#"
        const { value, enumerable } = Object.getOwnPropertyDescriptor(window, 'WebSocketStream');
        [value === WebSocketStream, enumerable, f.contentWindow.WebSocketError !== WebSocketError,
            new WebSocketError('m', { closeCode: 3000 }).closeCode, new WebSocketError().closeCode].join()"#), "true,false,true,3000,");
}

#[test]
fn websocket_streams_hold_back_the_side_that_is_ahead() {
    const MESSAGE: usize = 256 * 1024;
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let url = server(move |mut s, path| {
        if path == "/sends" {
            for _ in 0..100 {
                if send(&mut s, 2, &[7; MESSAGE]).is_err() { return; }
                count.fetch_add(1, Ordering::SeqCst);
            }
            let _ = send(&mut s, 1, b"last");
        }
        // The page's large message waits here until the server reads on.
        std::thread::sleep(Duration::from_millis(150));
        while receive(&mut s).is_ok_and(|(op, data)| op != 8 || send(&mut s, 8, &data).is_err()) {}
    });
    let mut tab = Tab::new("http://page.test/", "");
    tab.eval(&format!("var url = '{url}', reader; 0"));
    tab.run("const wss = new WebSocketStream(url + '/sends'); reader = (await wss.opened).readable.getReader();");
    // The count stops moving well short of the end: what is under way are the buffers of the
    // sockets and one message or so of the page's.
    let mut before = usize::MAX;
    while before != sent.load(Ordering::SeqCst) {
        before = sent.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(60));
        tab.page.poll(&mut FixedTextMeasurer);
    }
    assert!(before < 100, "the page takes messages nobody reads");
    assert_eq!(tab.run("let n = 0; for (;;) { const { value } = await reader.read(); if (value === 'last') break; n += value.length; } await reader.cancel(); return n;"), (100 * MESSAGE).to_string());
    let waited = tab.run(r#"
        const wss = new WebSocketStream(url + '/reads'), writer = (await wss.opened).writable.getWriter(), order = [];
        const small = writer.write('small').then(() => order.push('small')), start = Date.now();
        await writer.write(new Uint8Array(12 << 20));
        order.push(Date.now() - start > 80);
        wss.close();
        order.push((await wss.closed).closeCode);
        return order.join();
    "#);
    assert_eq!(waited, "small,true,1005");
}

#[test]
fn a_socket_belongs_to_the_window_that_opened_it() {
    let (to, gone) = mpsc::channel();
    let url = server(move |mut s, _| {
        let _ = send(&mut s, 1, b"hi");
        while receive(&mut s).is_ok() {}
        let _ = to.send(());
    });
    let mut tab = Tab::new("http://page.test/", "<!doctype html><body><iframe id=f srcdoc='<p>'></iframe>");
    assert_eq!(tab.run(&format!(r#"
        if (!f.contentDocument?.querySelector('p')) await new Promise(r => f.onload = r);
        const w = f.contentWindow, ws = new w.WebSocket('{url}'), e = await new Promise(r => ws.onmessage = r);
        return [e instanceof w.MessageEvent, e instanceof MessageEvent, e.data].join();
    "#)), "true,false,hi");
    tab.eval("f.remove(); 0");
    tab.page.poll(&mut FixedTextMeasurer);
    assert!(gone.recv_timeout(Duration::from_secs(2)).is_ok(), "the connection ends with its document");
}

/// A page that notes the states it is told about, its own, a forgotten status object's and its
/// worker's, in `log`.
const WATCHES_GEOLOCATION: &str = r#"
    window.log = [];
    const query = () => navigator.permissions.query({ name: 'geolocation' });
    window.own = await query();
    own.onchange = e => log.push(`page:${own.state}:${e.isTrusted}`);
    (await query()).addEventListener('change', e => log.push('dropped:' + e.target.state));
    const source = `navigator.permissions.query({ name: 'geolocation' }).then(s => {
        s.onchange = () => postMessage('worker:' + s.state);
        postMessage('worker:' + s.state);
    })`;
    window.worker = new Worker(URL.createObjectURL(new Blob([source])));
    await new Promise(heard => worker.onmessage = e => { log.push(e.data); heard(); });
    return log.splice(0).join();
"#;

/// What `log` holds once it has `n` entries, or after a while.
fn logged(tab: &mut Tab, n: usize) -> String {
    tab.run(&format!("const end = Date.now() + 3000; while (log.length < {n} && Date.now() < end) await new Promise(r => setTimeout(r, 1)); return log.splice(0).sort().join();"))
}

#[test]
fn a_decision_reaches_every_page_and_worker_of_the_profile() {
    let profile = RuntimeConfig::default();
    let mut tab = Tab::with_config("https://a.test/", "", profile.clone());
    let other_tab = Tab::with_config("https://a.test/settings", "", profile.clone());
    let mut other_site = Tab::with_config("https://b.test/", "", profile);
    let mut other_profile = Tab::new("https://a.test/", "");
    for tab in [&mut tab, &mut other_site, &mut other_profile] { assert_eq!(tab.run(WATCHES_GEOLOCATION), "worker:prompt"); }
    tab.page.collect_garbage();

    other_tab.page.set_permission("geolocation", Some(true)).unwrap();
    assert_eq!(logged(&mut tab, 3), "dropped:granted,page:granted:true,worker:granted");
    other_tab.page.set_permission("geolocation", Some(false)).unwrap();
    assert_eq!(logged(&mut tab, 3), "dropped:denied,page:denied:true,worker:denied");
    other_tab.page.set_permission("geolocation", Some(false)).unwrap();
    other_tab.page.forget_permissions();
    assert_eq!(logged(&mut tab, 3), "dropped:prompt,page:prompt:true,worker:prompt", "deciding the same again is no change");
    for tab in [&mut other_site, &mut other_profile] {
        assert_eq!(tab.run("await new Promise(r => setTimeout(r, 1)); return log + own.state"), "prompt", "another origin, another profile");
    }
    assert!(other_tab.page.set_permission("camera", Some(true)).is_err(), "the media host's to decide");
    assert!(other_tab.page.set_permission("nonsense", Some(true)).is_err());
}

#[test]
fn a_frame_hears_of_a_permission_while_it_is_shown_and_has_the_feature() {
    let html = r#"<!doctype html><body><iframe id=shown srcdoc="<p>"></iframe><iframe id=barred allow="geolocation 'none'" srcdoc="<p>"></iframe>"#;
    let mut tab = Tab::new("https://a.test/", html);
    let states = tab.run(r#"
        window.log = []; window.statuses = [];
        for (const frame of document.querySelectorAll('iframe')) {
            if (!frame.contentDocument?.querySelector('p')) await new Promise(r => frame.onload = r);
            const status = await frame.contentWindow.navigator.permissions.query({ name: 'geolocation' });
            statuses.push(status);
            status.onchange = () => log.push(frame.id + ':' + status.state);
        }
        return statuses.map(s => s.state).join();
    "#);
    assert_eq!(states, "prompt,denied");
    tab.page.set_permission("geolocation", Some(true)).unwrap();
    assert_eq!(logged(&mut tab, 1), "shown:granted");
    tab.eval("shown.remove(); 0");
    tab.page.set_permission("geolocation", None).unwrap();
    assert_eq!(tab.run("await new Promise(r => setTimeout(r, 1)); statuses[0].dispatchEvent(new Event('change')); return log + statuses.map(s => s.state).join()"),
        "granted,denied", "a removed frame is told nothing");
}

/// Notes every cookie change the stores of the page and its frame tell of.
const WATCHES_COOKIES: &str = r#"
    window.log = [];
    for (const [who, view] of [['page', window], ...Array.from(frames, f => ['frame', f])]) {
        view.cookieStore.onchange = e => log.push([who, ...e.changed.map(c => `${c.name}=${c.value}`), ...e.deleted.map(c => '-' + c.name)].join(' '));
    }
    return 'watching';
"#;

#[test]
fn a_store_hears_of_cookies_the_network_and_other_tabs_set() {
    let cookies = Arc::new(makepad_web_runtime::SharedCookieJar::in_memory());
    let profile = RuntimeConfig { shared_cookies: Some(cookies), ..RuntimeConfig::default() };
    let transport = || routes(&[
        ("https://a.test/set", 200, &[("Set-Cookie", "n=1; Path=/")], ""),
        ("https://a.test/hidden", 200, &[("Set-Cookie", "sealed=1; Path=/; HttpOnly")], ""),
        ("https://a.test/hop", 302, &[("Set-Cookie", "hop=1; Path=/"), ("Location", "/end")], ""),
        ("https://a.test/end", 200, &[], ""),
    ]);
    let mut tab = Tab::with_transport("https://a.test/", "<!doctype html><body><iframe srcdoc='<p>'></iframe>", profile.clone(), transport());
    let mut other = Tab::with_transport("https://a.test/other", "", profile, transport());
    assert_eq!(tab.run(WATCHES_COOKIES), "watching");
    assert_eq!(other.run(WATCHES_COOKIES), "watching");
    tab.run("await fetch('/set')");
    assert_eq!(logged(&mut tab, 2), "frame n=1,page n=1");
    assert_eq!(logged(&mut other, 1), "page n=1", "another tab of the profile");
    tab.run("await fetch('/hidden'); await fetch('/hop')");
    assert_eq!(logged(&mut tab, 2), "frame hop=1,page hop=1", "no word of an HttpOnly cookie");
    assert_eq!(logged(&mut other, 1), "page hop=1");
    // The same again is no change; another expiry, `SameSite` or `Secure` is one.
    other.run("document.cookie = 'n=1; path=/'; document.cookie = 'n=1; path=/; samesite=strict'");
    assert_eq!(logged(&mut other, 1), "page n=1");
    assert_eq!(logged(&mut tab, 2), "frame n=1,page n=1");
    other.run("document.cookie = 'n=1; path=/; samesite=strict; secure'");
    assert_eq!(logged(&mut tab, 2), "frame n=1,page n=1");
    other.run("await cookieStore.delete('n')");
    assert_eq!(logged(&mut tab, 2), "frame -n,page -n");
}

#[test]
fn a_store_in_a_third_party_frame_sees_what_the_top_level_site_lets_it() {
    let frame = "<!doctype html><script>(async () => {
        const set = async o => cookieStore.set({ name: 'c', value: '1', ...o }).then(() => 'stored', e => e.name);
        const got = [await set({ sameSite: 'strict' }), await set({ sameSite: 'lax' }), await set({ sameSite: 'none' }), await set({ name: 'p', sameSite: 'none', partitioned: true })];
        got.push((await cookieStore.getAll()).map(c => c.name).join('+'));
        top.postMessage(got.join(), '*');
    })()</script>";
    let frames = |top: &str| {
        let transport = routes(&[("https://third.test/f", 200, &[("Content-Type", "text/html")], frame)]);
        let mut tab = Tab::with_transport(top, "<!doctype html><body>", RuntimeConfig::default(), transport);
        tab.run("const heard = new Promise(r => onmessage = e => r(e.data)); document.body.append(Object.assign(document.createElement('iframe'), { src: 'https://third.test/f' })); return heard;")
    };
    assert_eq!(frames("https://first.test/"), "TypeError,TypeError,stored,stored,c+p");
    assert_eq!(frames("https://www.third.test/"), "stored,stored,stored,stored,c+p", "the same site is no third party");
}

/// Answers every request with an empty page and tells of it.
struct Sink(mpsc::Sender<RawHttpRequest>);
impl NetTransport for Sink {
    fn round_trip(&self, request: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let _ = self.0.send(request.clone());
        Ok(RawHttpResponse::new(200, ""))
    }
}

fn next_path(sent: &mpsc::Receiver<RawHttpRequest>) -> String {
    sent.recv_timeout(Duration::from_secs(5)).expect("a request").url.path().to_owned()
}

#[test]
fn what_is_left_for_later_goes_in_time_or_with_its_document() {
    let (to, sent) = mpsc::channel();
    let html = "<!doctype html><body><iframe id=f srcdoc='<p>'></iframe><iframe id=g srcdoc='<p>'></iframe>";
    let mut tab = Tab::with_transport("https://a.test/page#part", html, RuntimeConfig::default(), Sink(to));
    assert_eq!(tab.run("window.now = fetchLater('/now?q#part', { activateAfter: 0 }); return now.activated"), "false", "not while this task runs");
    let request = sent.recv_timeout(Duration::from_secs(5)).unwrap();
    let field = |request: &RawHttpRequest, name: &str| request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    assert_eq!((request.method.as_str(), request.url.path(), field(&request, "Referer").as_deref()), ("GET", "/now", Some("https://a.test/page")));
    assert_eq!(tab.run("while (!now.activated) await new Promise(r => setTimeout(r, 1)); return 'sent'"), "sent");

    let asked = Instant::now();
    tab.run("fetchLater('/soon', { method: 'POST', body: new URLSearchParams({ a: 1 }), activateAfter: 40 })");
    let request = sent.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(asked.elapsed() >= Duration::from_millis(40), "sent too early");
    assert_eq!((request.method.as_str(), request.url.path(), &request.body[..]), ("POST", "/soon", &b"a=1"[..]));
    assert!(field(&request, "Content-Type").unwrap().starts_with("application/x-www-form-urlencoded"));

    tab.run(r#"
        for (const frame of [f, g]) if (!frame.contentDocument?.querySelector('p')) await new Promise(r => frame.onload = r);
        const stop = new AbortController(), { signal } = stop;
        fetchLater('/left'); fetchLater('/far', { activateAfter: 1e300 }); fetchLater('/aborted', { signal });
        fetchLater('/aborted', { signal, activateAfter: 30 });
        f.contentWindow.fetchLater('/removed'); g.contentWindow.fetchLater('/navigated');
        stop.abort();
        window.dropped = f.contentWindow.fetchLater;
    "#);
    tab.page.collect_garbage();
    assert!(sent.recv_timeout(Duration::from_millis(60)).is_err(), "held back while the documents are there");
    tab.eval("f.remove(); 0");
    assert_eq!(next_path(&sent), "/removed");
    assert_eq!(tab.run("try { dropped('/x'); } catch (e) { return e.name; }"), "TypeError", "a document that is gone");
    tab.run("await new Promise(r => { g.onload = r; g.srcdoc = '<p>'; })");
    assert_eq!(next_path(&sent), "/navigated");
    drop(tab);
    let mut rest = [next_path(&sent), next_path(&sent)];
    rest.sort();
    assert_eq!(rest, ["/far", "/left"]);
    assert!(sent.recv_timeout(Duration::from_secs(5)).is_err(), "nothing else, and the tab's threads end");
}

#[test]
fn a_document_holds_back_its_share_at_most() {
    let mut tab = Tab::with_transport("https://a.test/", "<!doctype html><body><iframe id=f srcdoc='<p>'></iframe>", RuntimeConfig::default(), Sink(mpsc::channel().0));
    // A URL and a text's `Content-Type` count with the body.
    tab.eval(r#"
        var later = (w, size, url = 'https://b.test/', more) => {
            const body = 'x'.repeat(size - url.length - 'Content-Typetext/plain;charset=UTF-8'.length);
            try { return w.fetchLater(url, { method: 'POST', referrer: '', body, ...more }).activated; }
            catch (e) { return [e instanceof w.QuotaExceededError ? 'quota' : e.name, e.quota, e.requested].join(':'); }
        }; 0"#);
    assert_eq!(tab.run(r#"
        if (!f.contentDocument?.querySelector('p')) await new Promise(r => f.onload = r);
        const stop = new AbortController(), w = f.contentWindow;
        return [later(window, 65537), later(window, 40000, undefined, { signal: stop.signal }), later(window, 30000), later(w, 30000),
            later(w, 30000, 'https://c.test/'), stop.abort(), later(w, 65536), later(window, 100)].join();
    "#), "quota:65536:65537,false,quota:25536:30000,quota:25536:30000,false,,false,quota:0:100", "one quota for a page and its frames, per origin asked");
    assert_eq!(tab.run(r#"
        const frame = (attributes, size) => new Promise(heard => {
            onmessage = e => heard(e.data);
            const srcdoc = `<script>var later = ${later}; parent.postMessage(later(window, ${size}), '*')</` + 'script>';
            document.body.append(Object.assign(document.createElement('iframe'), { sandbox: 'allow-scripts', srcdoc, ...attributes }));
        });
        return [await frame({}, 8193), await frame({}, 8192), await frame({ allow: 'deferred-fetch' }, 65536), await frame({ allow: "deferred-fetch-minimal 'none'" }, 100)].join();
    "#), "quota:8192:8193,false,false,quota:0:100", "a frame of another origin has a share of its own");
    assert_eq!(tab.run(r#"
        const names = [];
        for (const [url, init] of [[], ['/', { activateAfter: -1 }], ['/', { activateAfter: NaN }], ['http://b.test/'], ['data:,x'],
            ['/', { signal: AbortSignal.abort() }], ['/', { method: 'POST', duplex: 'half', body: new ReadableStream }]]) {
            try { url ? fetchLater(url, init) : fetchLater(); names.push('none'); } catch (e) { names.push(e.name); }
        }
        const worker = new Worker(URL.createObjectURL(new Blob(['postMessage(typeof fetchLater + typeof FetchLaterResult)'])));
        names.push(await new Promise(r => worker.onmessage = e => r(e.data)));
        return names.join();
    "#), "TypeError,RangeError,TypeError,TypeError,TypeError,AbortError,TypeError,undefinedundefined");
}

/// Serves scripts, sheets and text that no cache may keep, and lists what it was asked for.
struct Uncached(Arc<Mutex<Vec<String>>>);
impl NetTransport for Uncached {
    fn round_trip(&self, request: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let dest = request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("Sec-Fetch-Dest")).map_or("", |(_, v)| v);
        let mut asked = self.0.lock().unwrap();
        asked.push(format!("{} {dest}", request.url.path()));
        if request.url.path() == "/retry.txt" && asked.iter().filter(|s| s.starts_with("/retry.txt ")).count() == 1 {
            let mut answer = RawHttpResponse::new(404, "missing");
            answer.headers.push(("Cache-Control".into(), "no-store".into()));
            return Ok(answer);
        }
        let (mime, body) = match request.url.path().rsplit('.').next() {
            Some("css") => ("text/css", "body { color: rgb(1, 2, 3) }"),
            Some("js") => ("text/javascript", "log.push('ran')"),
            Some("txt") => ("text/plain", "text"),
            _ => return Err(NetError::NoMockRoute),
        };
        let mut answer = RawHttpResponse::new(200, body);
        answer.headers = vec![("Content-Type".into(), mime.into()), ("Cache-Control".into(), "no-store".into())];
        Ok(answer)
    }
}

#[test]
fn a_failed_preload_fires_error_and_leaves_no_response_for_fetch() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut tab = Tab::with_transport("https://a.test/", "<!doctype html><body>", RuntimeConfig::default(), Uncached(asked.clone()));
    assert_eq!(tab.run(r#"
        const event = await new Promise(resolve => {
            const link = document.createElement('link');
            link.rel = 'preload'; link.setAttribute('as', 'fetch'); link.setAttribute('crossorigin', '');
            link.href = '/retry.txt'; link.onload = link.onerror = e => resolve(e.type);
            document.head.append(link);
        });
        return event + ':' + await (await fetch('/retry.txt')).text();
    "#), "error:text");
    assert_eq!(asked.lock().unwrap().iter().filter(|s| s.starts_with("/retry.txt ")).count(), 2);
}

#[test]
fn a_preload_and_the_request_it_is_for_load_once() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let html = "<!doctype html><script>var log = [], loaded = name => log.push(name)</script>
        <link rel=preload as=style href=/a.css onload=\"loaded('style'); this.removeAttribute('onload'); this.rel = 'stylesheet'\">
        <link rel=preload as=script href=/a.js onload=\"loaded('script')\">
        <link rel=preload as=fetch crossorigin href=/a.txt onload=\"loaded('fetch')\">
        <link rel=preload as=font type=font/woff crossorigin href=/a.woff onload=\"loaded('font')\" onerror=\"loaded('no font')\">
        <link rel=preload as=style type=text/less href=/b.css><link rel=preload as=script media=print href=/b.js>
        <link rel=preload as=font type=font/none crossorigin href=/b.woff>
        <link rel=preload as=video href=/b.mp4><link rel=preload href=/b.txt><body>";
    let mut tab = Tab::with_transport("https://a.test/", html, RuntimeConfig::default(), Uncached(asked.clone()));
    assert_eq!(tab.run(r#"
        while (log.length < 4 || getComputedStyle(document.body).color !== 'rgb(1, 2, 3)') await new Promise(r => setTimeout(r, 1));
        const add = (tag, attributes) => new Promise((ok, no) => {
            const e = document.createElement(tag);
            for (const name in attributes) e.setAttribute(name, attributes[name]);
            (e.onload = ok, e.onerror = no, document.head.append(e));
        });
        log.sort();
        await add('script', { src: '/a.js' });
        log.push(await (await fetch('/a.txt')).text());
        await add('script', { src: '/c.js' });
        await add('link', { rel: 'preload', as: 'script', href: '/c.js' });
        const both = add('link', { rel: 'preload', as: 'script', href: '/d.js' });
        await Promise.all([both, add('script', { src: '/d.js' })]);
        return [...log, ...['a.css', 'a.js', 'c.js', 'd.js'].map(name => performance.getEntriesByName('https://a.test/' + name).length)].join();
    "#), "fetch,no font,script,style,ran,text,ran,ran,1,1,1,1");
    let mut asked = std::mem::take(&mut *asked.lock().unwrap());
    asked.retain(|request| !request.starts_with("/favicon"));
    asked.sort();
    assert_eq!(asked, ["/a.css style", "/a.js script", "/a.txt empty", "/a.woff font", "/c.js script", "/d.js script"]);
}

/// Answers scripts and text tracks, and keeps the mode and destination of every request.
struct Purposes(Arc<Mutex<Vec<String>>>);
impl NetTransport for Purposes {
    fn round_trip(&self, request: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let field = |name: &str| request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map_or("", |(_, v)| v);
        let path = request.url.path();
        self.0.lock().unwrap().push(format!("{path} {} {}", field("Sec-Fetch-Mode"), field("Sec-Fetch-Dest")));
        let (mime, body) = match path {
            "/classic.js" => ("text/javascript", "importScripts('/imported.js'); postMessage(0)"),
            "/module.js" => ("text/javascript", "import '/dependency.js'; postMessage(0)"),
            "/t.vtt" => ("text/vtt", "WEBVTT"),
            _ => ("text/javascript", ""),
        };
        let mut answer = RawHttpResponse::new(200, body);
        answer.headers.push(("Content-Type".into(), mime.into()));
        Ok(answer)
    }
}

#[test]
fn a_request_says_what_it_is_for() {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let html = "<!doctype html><script>var ended = [], end = e => ended.push(e.localName)</script><link rel=preload as=track crossorigin href=/t.vtt>
        <video src=/v.mp4 crossorigin onerror=end(this)><track default src=/t.vtt onload=end(this)></video>
        <audio src=/a.mp3 crossorigin onerror=end(this)></audio><video crossorigin><source src=/s.mp4 onerror=end(this)></video>";
    let mut tab = Tab::with_transport("https://a.test/", html, RuntimeConfig::default(), Purposes(asked.clone()));
    assert_eq!(tab.run(r#"
        const ready = (url, options) => new Promise((ok, no) => {
            const worker = new Worker(url, options);
            worker.onmessage = () => { worker.terminate(); ok(); };
            worker.onerror = e => no(new Error(e.message));
        });
        await ready('/classic.js');
        await ready('/module.js', { type: 'module' });
        await ready(URL.createObjectURL(new Blob(["importScripts('https://a.test/first.js'); postMessage(0)"])));
        await ready(URL.createObjectURL(new Blob(["import 'https://a.test/second.js'; postMessage(0)"], { type: 'text/javascript' })), { type: 'module' });
        while (ended.length < 4) await new Promise(r => setTimeout(r, 1));
        return ended.sort().join();
    "#), "audio,source,track,video");
    let mut asked = std::mem::take(&mut *asked.lock().unwrap());
    asked.retain(|request| !request.starts_with("/favicon"));
    asked.sort();
    assert_eq!(asked, ["/a.mp3 cors audio", "/classic.js same-origin worker", "/dependency.js cors script", "/first.js no-cors script", "/imported.js no-cors script",
        "/module.js same-origin worker", "/s.mp4 cors video", "/second.js cors script", "/t.vtt cors track", "/v.mp4 cors video"]);
}

/// Opens databases and awaits requests for the IndexedDB tests.
const IDB: &str = r#"
    const done = r => new Promise((ok, no) => { r.onsuccess = () => ok(r.result); r.onerror = e => { e.preventDefault(); no(r.error); }; });
    const open = (name, version, upgrade, aborted) => new Promise((ok, no) => {
        const r = indexedDB.open(name, version);
        r.onupgradeneeded = () => upgrade(r.result, r.transaction, r);
        r.onsuccess = () => ok(r.result);
        r.onerror = e => { e.preventDefault(); no(r.error); };
    });
    const thrown = f => { try { f(); return 'none'; } catch (e) { return e.name; } };
"#;

#[test]
fn an_upgrade_changes_its_schema_in_the_order_script_asked() {
    let mut tab = Tab::new("https://a.test/", "");
    assert_eq!(tab.run(&format!(r#"{IDB}
        const log = [];
        const db = await open('books', 1, (db, tx) => {{
            const store = db.createObjectStore('a'), index = store.createIndex('by', 'n');
            store.put({{ n: 1 }}, 'k');
            store.name = 'b'; index.name = 'of';
            log.push([...db.objectStoreNames, ...tx.objectStoreNames, store.name, ...store.indexNames, index.name].join('+'));
            store.put({{ n: 2 }}, 'l');
            index.count().onsuccess = e => log.push('of ' + e.target.result);
            store.deleteIndex('of');
            log.push(thrown(() => index.count()), thrown(() => store.index('of')));
            db.createObjectStore('gone').put(1, 1);
            db.deleteObjectStore('gone');
            log.push(thrown(() => db.createObjectStore('b')), thrown(() => store.name = 'b'));
        }});
        const store = db.transaction('b').objectStore('b');
        log.push(await done(store.count()), [...db.objectStoreNames], store.indexNames.length, thrown(() => store.name = 'c'));
        db.close();
        return log.join();
    "#)), "b+b+b+of+of,InvalidStateError,NotFoundError,ConstraintError,none,of 2,2,b,0,InvalidStateError");
}

#[test]
fn an_upgrade_given_up_leaves_the_schema_as_it_was() {
    let mut tab = Tab::new("https://a.test/", "");
    assert_eq!(tab.run(&format!(r#"{IDB}
        (await open('d', 1, db => db.createObjectStore('old').createIndex('i', 'n'))).close();
        const log = [];
        let kept, made, index, inside;
        const failed = await open('d', 2, (db, tx, request) => {{
            kept = tx.objectStore('old'); index = kept.index('i'); made = db.createObjectStore('new'); inside = db;
            kept.name = 'renamed'; index.name = 'j'; kept.createIndex('k', 'k');
            tx.abort();
            log.push(thrown(() => tx.abort()), [...db.objectStoreNames].join('+'), db.version);
        }}).catch(e => e.name);
        log.push(failed, kept.name, index.name, [...kept.indexNames].join('+'), made.name, made.indexNames.length, thrown(() => made.put(1, 1)));
        const db = await open('d', 1, () => log.push('upgraded'));
        log.push([...db.objectStoreNames].join('+'));
        const tx = db.transaction('old', 'readwrite');
        await done(tx.objectStore('old').count());
        await new Promise(r => setTimeout(r, 0));
        log.push(thrown(() => tx.abort()));
        db.close();
        return log.join();
    "#)), "InvalidStateError,old,1,AbortError,old,i,i,new,0,InvalidStateError,old,InvalidStateError",
        "names and stores go back, and a transaction with nothing left commits");
}

#[test]
fn a_frame_of_another_site_has_database_interfaces_of_its_own() {
    let frame = r#"<!doctype html><script>
        const all = (o, ...names) => names.map(n => o instanceof window[n]).join('+');
        const request = indexedDB.open('f', 1), log = [all(indexedDB, 'IDBFactory'), all(request, 'IDBOpenDBRequest', 'IDBRequest', 'EventTarget')];
        request.onupgradeneeded = e => {
            const db = request.result, store = db.createObjectStore('s');
            log.push(all(e, 'IDBVersionChangeEvent', 'Event'), all(db, 'IDBDatabase'), all(request.transaction, 'IDBTransaction'),
                all(store, 'IDBObjectStore'), all(store.createIndex('i', 'n'), 'IDBIndex'), all(db.objectStoreNames, 'DOMStringList'));
            store.put({ n: [1] }, 1);
            store.openCursor(IDBKeyRange.bound(0, 2)).onsuccess = e => {
                const cursor = e.target.result;
                log.push(all(e, 'Event'), all(cursor, 'IDBCursorWithValue', 'IDBCursor'), all(cursor.value, 'Object'), all(cursor.value.n, 'Array'),
                    all(IDBKeyRange.only(1), 'IDBKeyRange'));
                try { store.get(NaN); } catch (e) { log.push(all(e, 'DOMException')); }
            };
        };
        request.onsuccess = async () => {
            request.result.close();
            log.push(all(await indexedDB.databases(), 'Array'));
            top.postMessage(log.join(), '*');
        };
    </script>"#;
    let transport = routes(&[("https://b.test/f", 200, &[("Content-Type", "text/html")], frame)]);
    let mut tab = Tab::with_transport("https://a.test/", "<!doctype html><body>", RuntimeConfig::default(), transport);
    assert_eq!(tab.run("const heard = new Promise(r => onmessage = e => r(e.data)); document.body.append(Object.assign(document.createElement('iframe'), { src: 'https://b.test/f' })); return heard;"),
        "true,true+true+true,true+true,true,true,true,true,true,true,true+true,true,true,true,true,true");
}

#[test]
fn an_embedded_site_has_databases_apart_from_its_own_pages() {
    let frame = r#"<!doctype html><script>onmessage = async () => {
        const names = async () => (await indexedDB.databases()).map(d => d.name).sort().join('+');
        const before = await names();
        indexedDB.open('framed').onsuccess = async e => { e.target.result.close(); top.postMessage([before, await names()].join('|'), '*'); };
    }; top.postMessage('ready', '*');</script>"#;
    let config = RuntimeConfig::default();
    let tab = |url: &str| {
        let transport = routes(&[("https://b.test/f", 200, &[("Content-Type", "text/html")], frame)]);
        Tab::with_transport(url, "<!doctype html><body>", RuntimeConfig { shared_idb: config.shared_idb.clone(), ..config.clone() }, transport)
    };
    let framed = "
        const f = document.createElement('iframe'), next = () => new Promise(r => onmessage = e => r(e.data));
        f.src = 'https://b.test/f';
        const ready = next(); document.body.append(f); await ready;
        const answer = next(); f.contentWindow.postMessage(0, '*'); return answer;";
    let mut own = tab("https://b.test/");
    own.run(&format!("{IDB} (await open('own', 1, () => {{}})).close();"));
    assert_eq!(tab("https://a.test/").run(framed), "|framed");
    assert_eq!(tab("https://www.a.test/").run(framed), "framed|framed", "the same site embeds it");
    assert_eq!(tab("https://c.test/").run(framed), "|framed");
    let names = "return (await indexedDB.databases()).map(d => d.name).sort().join('+')";
    assert_eq!(own.run(names), "own");
    assert_eq!(own.run("return new Promise(r => new Worker(URL.createObjectURL(new Blob([`indexedDB.databases().then(all => postMessage(all.map(d => d.name).join('+')))`]))).onmessage = e => r(e.data))"), "own", "a worker of the page");
    assert_eq!(tab("https://www.b.test/").run(framed), "own|framed+own", "a page of its site is no other site");

    // The frame in a process of its own, which has but its storage to tell who embeds it.
    let hosted = |top: &str| {
        let (top, frame) = (Url::parse(top).unwrap(), Url::parse("https://b.test/f").unwrap());
        let grant = StorageGrant::for_document(&top, &frame, Arc::default(), Arc::default(), 1 << 20).unwrap();
        let config = RuntimeConfig { shared_idb: config.shared_idb.clone(), storage_client: Some(grant.client()), ..config.clone() };
        Tab::with_config("https://b.test/f", "", config).run(names)
    };
    assert_eq!([hosted("https://a.test/"), hosted("https://d.test/"), hosted("https://b.test/")], ["framed", "", "framed+own"]);
}

#[test]
fn a_connection_that_closes_late_blocks_the_next_version() {
    let mut tab = Tab::new("https://a.test/", "");
    assert_eq!(tab.run(&format!(r#"{IDB}
        const log = [], next = version => new Promise(ok => {{
            const r = indexedDB.open('d', version);
            r.onblocked = () => log.push('blocked');
            r.onsuccess = () => {{ log.push(version); ok(r.result); }};
        }});
        const first = await open('d', 1, () => {{}});
        first.onversionchange = async () => {{ await null; first.close(); }};
        const second = await next(2);
        second.onversionchange = () => setTimeout(() => second.close(), 0);
        (await next(3)).close();
        return log.join();
    "#)), "2,blocked,3");
}
