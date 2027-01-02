#![forbid(unsafe_code)]
//! The borders of a document: local files, this machine and its networks, its Content Security
//! Policy, the frames it embeds, and what one key derivation may cost. Every refusal stands next
//! to the same request made where it is allowed.

use makepad_web_net::ws::accept_key;
use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    ClipboardHost, ClipboardPayload, ClipboardReadPolicy, FixedTextMeasurer, MemoryClipboardHost, PageCommand, PageEvent, Size, WebInputEvent,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(10);

/// A network whose requests the test still sees once a page has it.
#[derive(Clone)]
struct Network(Arc<MockTransport>);
impl NetTransport for Network {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> { self.0.round_trip(req, limits) }
}
impl Network {
    /// Answers `GET` for each address with fields and a body.
    fn new(routes: &[(&str, &[(&str, &str)], &str)]) -> Self {
        let mut mock = MockTransport::default();
        for &(address, fields, body) in routes {
            let status = if fields.iter().any(|f| f.0 == "Location") { 302 } else { 200 };
            let mut answer = RawHttpResponse::new(status, body);
            answer.headers.extend(fields.iter().map(|&(name, value)| (name.into(), value.into())));
            mock.insert("GET", &Url::parse(address).unwrap(), answer);
        }
        Self(Arc::new(mock))
    }
    fn asked(&self, address: &str) -> bool { self.0.requests().iter().any(|r| r.url.to_string() == address) }
}

struct Tab {
    page: PageSession,
    woken: mpsc::Receiver<()>,
    console: Vec<String>,
    #[cfg(feature = "rtc")]
    log: Vec<RuntimeEvent>,
}

impl Tab {
    fn make(config: RuntimeConfig, open: impl FnOnce(Size, RuntimeConfig) -> PageSession) -> Self {
        let (wake, woken) = mpsc::channel();
        let config = RuntimeConfig { wake: Some(Arc::new(move || { let _ = wake.send(()); })), ..config };
        Self {
            page: open(Size::new(400., 300.), config), woken, console: Vec::new(),
            #[cfg(feature = "rtc")]
            log: Vec::new(),
        }
    }

    /// A page over real sockets.
    fn online(config: RuntimeConfig, base: &str, html: &str) -> Self {
        let mut tab = Self::make(config, PageSession::new);
        tab.load(base, html);
        tab
    }

    fn over(network: &Network, config: RuntimeConfig, base: &str, html: &str) -> Self {
        let mut tab = Self::make(config, |size, config| PageSession::with_transport(size, config, network.clone()));
        tab.load(base, html);
        tab
    }

    fn load(&mut self, base: &str, html: &str) { self.send(PageCommand::LoadHtml { base_url: base.into(), html: html.into() }); }

    fn keep(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut value = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value: v, .. }) => {
                    assert!(ok, "{v}");
                    value = Some(v);
                }
                RuntimeEvent::Page(PageEvent::Console { message, .. }) => self.console.push(message),
                #[cfg(feature = "rtc")]
                event => self.log.push(event),
                #[cfg(not(feature = "rtc"))]
                _ => {}
            }
        }
        value
    }

    fn send(&mut self, command: PageCommand) -> Option<String> {
        let events = self.page.handle_command(command, &mut FixedTextMeasurer);
        self.keep(events)
    }

    fn eval(&mut self, source: &str) -> String { self.send(PageCommand::EvalJs { id: 1, source: source.into() }).expect("a value") }

    fn turn(&mut self, longest: Duration) {
        let _ = self.woken.recv_timeout(self.page.next_wakeup().map_or(longest, |due| due.min(longest)));
        let events = self.page.poll(&mut FixedTextMeasurer);
        self.keep(events);
    }

    fn until(&mut self, condition: &str) {
        let deadline = Instant::now() + WAIT;
        while self.eval(condition) != "true" {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no end: {condition}; {}", self.eval("JSON.stringify([globalThis.out, globalThis.heard])"));
            self.turn(left.min(Duration::from_millis(50)));
        }
    }

    /// Runs the async function body `source` to its end; what it returns as a string.
    fn run(&mut self, source: &str) -> String {
        self.eval(&format!("globalThis.out = undefined; (async () => {{ {source} }})().then(v => out = String(v), e => out = `threw ${{e?.name}}: ${{e?.message}}`); 0"));
        self.until("out !== undefined");
        self.eval("out")
    }

    /// What the user's hand allows for the next seconds.
    fn click(&mut self) { self.send(PageCommand::Input(WebInputEvent::MouseDown { x: 390., y: 290., button: 0, clicks: 1 })); }
}

/// A server on loopback that answers everything and keeps what it was sent: the request lines of
/// HTTP and WebSocket connections, and how many datagrams came for the same port. `/page/x` is a
/// document whose policy is `connect-src 'x'`.
struct Loopback { port: u16, lines: Arc<Mutex<Vec<String>>>, connections: Arc<AtomicUsize>, datagrams: UdpSocket }

impl Loopback {
    fn new() -> Self {
        let (listener, datagrams) = (0..64).find_map(|_| {
            let tcp = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let udp = UdpSocket::bind(tcp.local_addr().unwrap()).ok()?;
            Some((tcp, udp))
        }).expect("a port free for both");
        datagrams.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (lines, connections) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (log, count) = (lines.clone(), connections.clone());
        std::thread::spawn(move || for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            count.fetch_add(1, Ordering::SeqCst);
            let log = log.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut length, mut key) = (String::new(), 0, None);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" { break; }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") { length = value.trim().parse().unwrap(); }
                        if name.eq_ignore_ascii_case("sec-websocket-key") { key = Some(value.trim().to_owned()); }
                    }
                    head.push_str(&line);
                }
                let _ = reader.read_exact(&mut vec![0; length]);
                let Some(request) = head.lines().next() else { return };
                let mut words = request.split(' ');
                let (method, path) = (words.next().unwrap(), words.next().unwrap_or_default());
                if let Some(list) = path.strip_prefix("/page/") {
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Security-Policy: connect-src '{list}'\r\nContent-Length: 6\r\nConnection: close\r\n\r\n<body>");
                    return;
                }
                log.lock().unwrap().push(format!("{method} {path}"));
                let Some(key) = key else {
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                    return;
                };
                let _ = write!(stream, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", accept_key(&key));
                let _ = reader.read(&mut [0; 64]);
            });
        });
        Self { port, lines, connections, datagrams }
    }

    /// Waits for a datagram.
    fn datagram(&self) -> bool {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self.datagrams.recv(&mut [0; 2048]).is_ok() { return true; }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }
    /// Everything that reached this machine: connections and datagrams.
    fn reached(&self) -> usize {
        let datagrams = std::iter::from_fn(|| self.datagrams.recv(&mut [0; 2048]).ok()).count();
        self.connections.load(Ordering::SeqCst) + datagrams
    }
    fn lines(&self) -> Vec<String> {
        let mut lines = self.lines.lock().unwrap().clone();
        lines.sort();
        lines
    }
}

/// Defines `reach(host)`: what each way to connect makes of `host`.
const REACH: &str = "const reach = async host => {
    const settled = p => p.then(() => 'yes', e => { console.log(`${host}: ${e}`); return 'no'; });
    const event = (target, yes) => new Promise(done => { target['on' + yes] = () => done('yes'); target.onerror = () => done('no'); });
    const xhr = new XMLHttpRequest(), sent = event(xhr, 'load');
    try { xhr.open('GET', `http://${host}/xhr`); xhr.send(); } catch {}
    const got = [await settled(fetch(`http://${host}/fetch`)), await sent];
    try { const ws = new WebSocket(`ws://${host}/ws`); got.push(await event(ws, 'open')); ws.close(); } catch { got.push('no'); }
    try { const ws = new WebSocketStream(`ws://${host}/wss`); got.push(await settled(ws.opened)); ws.close(); } catch { got.push('no'); }
    navigator.sendBeacon(`http://${host}/beacon`, 'b');
    return got.join();
};";

const ALL: [&str; 5] = ["GET /fetch", "GET /ws", "GET /wss", "GET /xhr", "POST /beacon"];

// ----- local files -----

#[test]
fn local_files_are_no_script_s_to_read() {
    let dir = std::env::temp_dir().join(format!("w0b-files-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [("secret.json", "{\"token\":1}"), ("look.css", "body { color: rgb(1, 2, 3) }"), ("page.html", "<link rel=stylesheet href=look.css><body>local")] {
        std::fs::write(dir.join(name), text).unwrap();
    }
    let path = dir.to_string_lossy().replace('\\', "/");
    let base = format!("file://{}{path}/page.html", if path.starts_with('/') { "" } else { "/" });
    assert!(!RuntimeConfig::default().allow_file_urls && !RuntimeConfig::chromium_macos().allow_file_urls, "the default shows no local file");

    let read = "const tries = [];
        for (const url of ['secret.json', location.href, 'look.css']) {
            tries.push(await fetch(url).then(r => r.text(), e => e.name));
            tries.push(await fetch(url, { mode: 'no-cors' }).then(r => r.text(), e => e.name));
            tries.push(await new Promise(done => {
                const x = new XMLHttpRequest(); x.onload = () => done(x.responseText); x.onerror = () => done('refused');
                try { x.open('GET', url); x.send(); } catch (e) { done(e.name); }
            }));
        }
        try { new Worker('secret.json'); tries.push('worker'); } catch (e) { tries.push(e.name); }
        return [...new Set(tries)].sort().join() + ' ' + origin;";
    for allow_file_urls in [false, true] {
        let mut tab = Tab::make(RuntimeConfig { allow_file_urls, ..Default::default() }, PageSession::new);
        tab.send(PageCommand::Navigate { url: base.clone() });
        if allow_file_urls {
            // Chosen by the user, a local page shows as it is, with its style sheet.
            tab.until("document.body !== null && getComputedStyle(document.body).color === 'rgb(1, 2, 3)'");
            assert_eq!(tab.eval("document.body.textContent"), "local");
        } else {
            tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
            assert_ne!(tab.eval("document.body?.textContent"), "local");
            tab.load(&base, "<body>");
        }
        let got = tab.run(read);
        assert!(got.ends_with(" null") && !got.contains("token") && !got.contains("rgb") && !got.contains("worker"), "{allow_file_urls}: {got}");
        assert!(got.contains("TypeError") && got.contains("SecurityError"), "{allow_file_urls}: {got}");
    }
    std::fs::remove_dir_all(&dir).unwrap();

    let web = Network::new(&[("https://home.test/data.json", &[("Content-Type", "application/json")], "{\"token\":1}")]);
    let mut tab = Tab::over(&web, RuntimeConfig::default(), "https://home.test/", "<body>");
    assert_eq!(tab.run("return (await (await fetch('data.json')).json()).token"), "1");
    assert_eq!(tab.run("return await new Promise(done => { const x = new XMLHttpRequest(); x.onload = () => done(x.responseText); x.open('GET', 'data.json'); x.send(); })"), "{\"token\":1}");
}

#[test]
fn a_web_frame_in_a_local_page_opens_no_local_file() {
    let dir = std::env::temp_dir().join(format!("w0b-frames-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.to_string_lossy().replace('\\', "/");
    let base = format!("file://{}{path}/", if path.starts_with('/') { "" } else { "/" });
    let file = format!("{base}secret.html");
    let attribute = |name: &str, value: &str| format!("f.{name} = {value:?}; document.body.append(f);");
    // Each way to a frame that shows the file; `f` tells when it has loaded something.
    let ways = [
        attribute("src", &file),
        attribute("srcdoc", &format!("<iframe src='{file}'></iframe>")),
        format!("f.loading = 'lazy'; {}", attribute("src", &file)),
        format!("f.name = 'inner'; document.body.append(f); const a = document.createElement('a'); a.href = '{file}'; a.target = 'inner'; document.body.append(a); a.click();"),
        format!("f.name = 'inner'; document.body.append(f); const g = document.createElement('form'); g.action = '{file}'; g.target = 'inner'; document.body.append(g); g.submit();"),
        format!("document.body.append(f); try {{ f.contentWindow.location = '{file}'; }} catch {{ top.postMessage('done', '*'); }}"),
        format!("top.postMessage('done', '*'); location = '{file}';"),
        format!("const a = document.createElement('a'); a.href = '{file}'; document.body.append(a); a.click(); top.postMessage('done', '*');"),
    ];
    let asks: Vec<String> = ways.iter().map(|way| format!("<!doctype html><body><script>onload = () => {{
        const f = document.createElement('iframe'); f.onload = () => top.postMessage('done', '*'); {way} }}</script>")).collect();
    std::fs::write(dir.join("secret.html"), "<script>top.postMessage('the file', '*')</script>").unwrap();
    for (n, ask) in asks.iter().enumerate() { std::fs::write(dir.join(format!("ask{n}.html")), ask).unwrap(); }
    let addresses: Vec<String> = (0..asks.len()).map(|n| format!("https://ask.test/{n}")).collect();
    let routes: Vec<(&str, &[(&str, &str)], &str)> = addresses.iter().zip(&asks).map(|(a, body)| (a.as_str(), &[HTML][..], body.as_str())).collect();
    let network = Network::new(&routes);
    let mut wrong = Vec::new();
    for (n, way) in ways.iter().enumerate() {
        let local = format!("{base}ask{n}.html");
        // A local document opens it; one of the web does not, whatever its origin and sandbox.
        for (document, sandbox, shown) in [
            (local.as_str(), "", true), (local.as_str(), "sandbox='allow-scripts allow-forms'", false),
            (addresses[n].as_str(), "", false), (addresses[n].as_str(), "sandbox='allow-scripts allow-forms'", false),
        ] {
            let config = RuntimeConfig { allow_file_urls: true, ..Default::default() };
            let mut tab = Tab::over(&network, config, &format!("{base}page.html"), LISTEN);
            tab.eval(&format!("document.body.insertAdjacentHTML('beforeend', `<iframe src='{document}' {sandbox}></iframe>`); 0"));
            tab.until(if shown { "heard.includes('the file')" } else { "heard.includes('done')" });
            tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
            for _ in 0..3 { tab.turn(Duration::from_millis(5)); }
            if tab.eval("heard.includes('the file')") != shown.to_string() { wrong.push(format!("{document} {sandbox}: {way}")); }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // History goes back to a file that a local page's frame has shown.
    let mut tab = Tab::over(&network, RuntimeConfig { allow_file_urls: true, ..Default::default() }, &format!("{base}page.html"), LISTEN);
    tab.eval(&format!("document.body.insertAdjacentHTML('beforeend', `<iframe src='{file}'></iframe>`); 0"));
    tab.until("heard.length === 1");
    std::fs::write(dir.join("next.html"), "<script>top.postMessage('next', '*')</script>").unwrap();
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    tab.eval(&format!("frames[0].location = '{base}next.html'; 0"));
    tab.until("heard.length === 2");
    tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    tab.eval("history.back(); 0");
    tab.until("heard.length === 3");
    assert_eq!(tab.eval("heard.join()"), "the file,next,the file");
    std::fs::remove_dir_all(&dir).unwrap();
}

// ----- this machine and its networks -----

#[test]
fn a_public_page_reaches_no_loopback_service() {
    let server = Loopback::new();
    let (port, page) = (server.port, "http://public.example/");
    let hosts = format!("[`127.0.0.1:{port}`, `127.1:{port}`, `localhost:{port}`, `[::ffff:127.0.0.1]:{port}`, `0.0.0.0:{port}`]");
    let ask = format!("{REACH} const all = []; for (const host of {hosts}) all.push(await reach(host)); return [...new Set(all)].join(' ')");

    // What the policy refuses sends nothing, whichever way script connects.
    let mut tab = Tab::online(RuntimeConfig::default(), page, "<body>");
    assert_eq!(tab.run(&ask), "no,no,no,no");
    let mut secure = Tab::online(RuntimeConfig::default(), "https://public.example/", "<body>");
    let transport = format!("const wt = new WebTransport('https://127.0.0.1:{port}/wt'); wt.closed.catch(() => 0); return wt.ready.then(() => 'yes', e => e.name)");
    assert_eq!(secure.run(&transport), "WebTransportError");
    let mixed = format!("const ws = new WebSocket('ws://127.0.0.1:{port}/mixed'); return new Promise(done => {{ ws.onopen = () => done('open'); ws.onerror = () => done('refused'); }})");
    assert_eq!(secure.run(&mixed), "refused");
    assert_eq!(server.reached(), 0, "{:?}", server.lines());

    // The same page where the embedder opted in, and the page of this machine itself.
    let local = format!("http://127.0.0.1:{port}/");
    for (base, allow_local_network) in [(page, true), (local.as_str(), false)] {
        server.lines.lock().unwrap().clear();
        let mut tab = Tab::online(RuntimeConfig { allow_local_network, ..Default::default() }, base, "<body>");
        assert_eq!(tab.run(&format!("{REACH} return reach('127.0.0.1:{port}')")), "yes,yes,yes,yes", "{base}: {:?}", tab.console);
        let deadline = Instant::now() + WAIT;
        while server.lines().len() < ALL.len() && Instant::now() < deadline { tab.turn(Duration::from_millis(5)); }
        assert_eq!(server.lines(), ALL, "{base}");
    }
    let mut secure = Tab::online(RuntimeConfig { allow_local_network: true, ..Default::default() }, "https://public.example/", "<body>");
    secure.eval(&format!("globalThis.wt = new WebTransport('https://127.0.0.1:{port}/wt'); wt.ready.catch(() => 0); wt.closed.catch(() => 0); 0"));
    assert!(server.datagram(), "the opted-in page sends its first packet");
}

// ----- Content Security Policy -----

#[test]
fn connect_src_holds_for_every_way_to_connect() {
    let server = Loopback::new();
    let port = server.port;
    let open = |list: &str| {
        let mut tab = Tab::make(RuntimeConfig::default(), PageSession::new);
        tab.send(PageCommand::Navigate { url: format!("http://127.0.0.1:{port}/page/{list}") });
        tab.until(&format!("location.pathname === '/page/{list}' && document.readyState === 'complete'"));
        tab
    };
    let ask = format!("{REACH} return reach('127.0.0.1:{port}')");
    let transport = format!("const wt = new WebTransport('https://127.0.0.1:{port}/wt'); wt.closed.catch(() => 0); return wt.ready.then(() => 'yes', e => e.name)");

    let mut tab = open("none");
    let page = server.reached();
    assert_eq!(tab.run(&ask), "no,no,no,no");
    assert_eq!(tab.run(&transport), "WebTransportError");
    assert_eq!(server.reached(), page, "{:?}", server.lines());

    let mut tab = open("self");
    assert_eq!(tab.run(&ask), "yes,yes,yes,yes", "{:?}", tab.console);
    let deadline = Instant::now() + WAIT;
    while server.lines().len() < ALL.len() && Instant::now() < deadline { tab.turn(Duration::from_millis(5)); }
    assert_eq!(server.lines(), ALL);
    tab.eval(&format!("globalThis.wt = new WebTransport('https://127.0.0.1:{port}/wt'); wt.ready.catch(() => 0); wt.closed.catch(() => 0); 0"));
    assert!(server.datagram(), "'self' lets the session start");
}

/// A page that keeps what its frames post in `heard`.
const LISTEN: &str = "<!doctype html><body><script>globalThis.heard = []; onmessage = e => heard.push(e.data);</script>";
const JS: (&str, &str) = ("Content-Type", "text/javascript");
const HTML: (&str, &str) = ("Content-Type", "text/html");
const NOSNIFF: (&str, &str) = ("X-Content-Type-Options", "nosniff");

#[test]
fn frame_scripts_meet_the_checks_of_page_scripts() {
    let say = |what: &str| format!("parent.postMessage('{what}', '*')");
    let end = "<script>window.onload = () => parent.postMessage('done', '*')</script>";
    let intact = "sha256-RmkWGJywYKARyh/lyQKJieUgngZMOra1C5sbDrXSnN8=";
    let web = |name: &str| format!("https://web.test/{name}");
    let cors = ("Access-Control-Allow-Origin", "*");
    // The frame, the policy of its response, and what it holds; then what it must say.
    let frames = [
        ("none", "script-src 'none'", format!("<script>{}</script><script src=run.js></script>", say("inline")), ""),
        ("hosts", "script-src https://web.test/run.js 'unsafe-inline'", format!("<script src=run.js></script><script src=moved.js></script><script src=html.js></script>{end}"), "run,done"),
        ("types", "script-src * 'unsafe-inline'", format!("<script src=html.js></script><script src=guess.js></script><script src=plain.js></script><script defer src=html.js></script><script async src=guess.js></script>{end}"), "plain,done"),
        ("sri", "script-src * 'unsafe-inline'", format!("<script src=https://cdn.test/intact.js crossorigin integrity='{intact}'></script><script src=https://cdn.test/run.js crossorigin integrity='{intact}'></script><script src=https://cdn.test/intact.js integrity='{intact}'></script>{end}"), "intact,done"),
        ("up", "upgrade-insecure-requests", format!("<script src=http://cdn.test/run.js></script>{end}"), "run,done"),
    ];
    let (run, intact_js) = (say("run"), say("intact"));
    let (html, guess, plain) = (say("html"), say("guess"), say("plain"));
    let mut routes: Vec<(String, Vec<(&str, &str)>, &str)> = vec![
        (web("run.js"), vec![JS], &run), (web("html.js"), vec![HTML, NOSNIFF], &html),
        (web("guess.js"), vec![("Content-Type", "text/plain"), NOSNIFF], &guess), (web("plain.js"), vec![("Content-Type", "text/plain")], &plain),
        (web("moved.js"), vec![("Location", "https://cdn.test/run.js")], ""),
        ("https://cdn.test/run.js".into(), vec![JS, NOSNIFF, cors], &run), ("https://cdn.test/intact.js".into(), vec![JS, NOSNIFF, cors], &intact_js),
    ];
    for (name, policy, body, _) in &frames { routes.push((web(name), vec![HTML, ("Content-Security-Policy", policy)], body)); }
    let routes: Vec<(&str, &[(&str, &str)], &str)> = routes.iter().map(|(a, f, b)| (a.as_str(), f.as_slice(), *b)).collect();
    let network = Network::new(&routes);
    let mut tab = Tab::over(&network, RuntimeConfig::default(), "https://home.test/", LISTEN);
    for (name, _, _, said) in &frames {
        let heard = tab.run(&format!("heard.length = 0; const f = document.createElement('iframe'); f.src = '{}';
            const loaded = new Promise(done => f.onload = done); document.body.append(f); await loaded; await new Promise(r => setTimeout(r, 5));
            return heard.sort((a, b) => (a === 'done') - (b === 'done')).join()", web(name)));
        assert_eq!(heard, *said, "{name}");
    }
    assert!(network.asked("https://cdn.test/run.js") && !network.asked("http://cdn.test/run.js"), "the insecure address was never asked for");
}

#[test]
fn the_policy_of_a_frame_holds_for_its_link_headers() {
    let links = "<https://cdn.test/a.js>; rel=preload; as=script, <https://cdn.test/b.css>; rel=preload; as=style, <moved.js>; rel=preload; as=script";
    let frame = |policy: &'static str| [HTML, ("Content-Security-Policy", policy), ("Link", links)];
    let (strict, open) = (frame("default-src 'none'; script-src https://web.test"), frame("script-src *; style-src *"));
    let network = |fields: &[(&str, &str)]| Network::new(&[
        ("https://web.test/f", fields, "<body>"), ("https://web.test/moved.js", &[("Location", "https://cdn.test/c.js")], ""),
        ("https://cdn.test/a.js", &[JS], ""), ("https://cdn.test/b.css", &[("Content-Type", "text/css")], ""), ("https://cdn.test/c.js", &[JS], ""),
    ]);
    for (fields, allowed) in [(&strict, false), (&open, true)] {
        let network = network(fields);
        let mut tab = Tab::over(&network, RuntimeConfig::default(), "https://home.test/", "<body><iframe src=https://web.test/f></iframe>");
        let asked = || ["a.js", "b.css", "c.js"].map(|name| network.asked(&format!("https://cdn.test/{name}")));
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline && !(network.asked("https://web.test/moved.js") && (!allowed || asked() == [true; 3])) { tab.turn(Duration::from_millis(5)); }
        tab.page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(200));
        assert!(network.asked("https://web.test/moved.js"));
        assert_eq!(asked(), [allowed; 3]);
    }
}

// ----- frames of other origins -----

/// The frame of `https://ask.test` runs the function body it is sent, and posts what comes of it.
const ASK: &str = "<body><script>onmessage = async e => {
    let out;
    try { out = await Object.getPrototypeOf(async function () {}).constructor(e.data)(); } catch (e) { out = e.name + (e instanceof DOMException || e instanceof Error ? '' : ' of another window'); }
    parent.postMessage(String(out), '*');
}; parent.postMessage('ready', '*');</script>";

/// Opens the asking frame with `attributes`, and returns what it answers to `source`.
fn ask_frame(tab: &mut Tab, attributes: &str, source: &str) -> String {
    tab.run(&format!("document.querySelector('iframe')?.remove(); const next = () => new Promise(r => onmessage = e => r(e.data));
        const ready = next(); document.body.insertAdjacentHTML('beforeend', `<iframe src='https://ask.test/f' {attributes}></iframe>`); await ready;
        const answer = next(); document.querySelector('iframe').contentWindow.postMessage({source:?}, '*'); return answer"))
}

#[test]
fn the_clipboard_asks_the_frame_s_own_permissions() {
    let clip = Arc::new(MemoryClipboardHost::new(ClipboardPayload::text("held")));
    let network = Network::new(&[("https://ask.test/f", &[HTML], ASK)]);
    let config = RuntimeConfig { clipboard_host: Some(clip.clone()), clipboard_read_policy: ClipboardReadPolicy::AllowAllForTests, ..Default::default() };
    let mut tab = Tab::over(&network, config, "https://home.test/", "<body>");
    tab.click();
    assert_eq!(tab.run("return navigator.clipboard.readText()"), "held", "the page itself may read");
    assert_eq!(ask_frame(&mut tab, "", "return navigator.clipboard.readText()"), "NotAllowedError");
    assert_eq!(ask_frame(&mut tab, "", "return navigator.clipboard.writeText('taken')"), "NotAllowedError");
    assert_eq!(ask_frame(&mut tab, "allow='clipboard-write'", "return navigator.clipboard.readText()"), "NotAllowedError", "one is not the other");
    assert_eq!((clip.write_count(), clip.current().text.as_deref()), (0, Some("held")));
    assert_eq!(ask_frame(&mut tab, "allow='clipboard-read; clipboard-write'", "await navigator.clipboard.writeText('given');
        const items = await navigator.clipboard.read(); return [await navigator.clipboard.readText(), items instanceof Array, items[0] instanceof ClipboardItem]"), "given,true,true");
}

/// A clipboard that keeps its answers until it is `open`.
struct HeldClipboard { held: MemoryClipboardHost, open: AtomicBool }
impl ClipboardHost for HeldClipboard {
    fn write(&self, origin: &str, payload: ClipboardPayload) -> Result<(), String> { self.held.write(origin, payload) }
    fn request_read(&self, origin: &str, id: u64) -> Result<(), String> { self.held.request_read(origin, id) }
    fn poll_read(&self, id: u64) -> Option<Result<ClipboardPayload, String>> { self.open.load(Ordering::SeqCst).then(|| self.held.poll_read(id)).flatten() }
}

/// What becomes of a frame while something it asked for is on its way.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fate { Stays, Removed, Navigated }

/// Runs `ask` in a page whose frame `f` is of its own origin, right before that frame meets `fate`.
/// Returns once the frame shows its next document, if it gets one.
fn ask_before(tab: &mut Tab, network: &Network, fate: Fate, ask: &str) {
    tab.run("globalThis.f = document.createElement('iframe'); f.src = 'https://home.test/f';
        const loaded = new Promise(r => f.onload = r); document.body.append(f); await loaded; return 0");
    match fate {
        Fate::Stays => { tab.eval(&format!("{ask}; 0")); }
        Fate::Removed => { tab.eval(&format!("{ask}; f.remove(); 0")); }
        Fate::Navigated => {
            tab.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
            while tab.woken.try_recv().is_ok() {}
            tab.eval("f.src = 'https://ask.test/f'; 0");
            // The answer waits for the next turn, so the old document is still the one that asks.
            let deadline = Instant::now() + WAIT;
            while !network.asked("https://ask.test/f") && Instant::now() < deadline { std::thread::yield_now(); }
            tab.woken.recv_timeout(WAIT).unwrap();
            assert_eq!(tab.eval(&format!("{ask}; f.contentWindow.location.href")), "https://home.test/f");
            tab.until("heard.includes('ready')");
        }
    }
}

#[test]
fn what_a_gone_frame_asked_for_is_dropped() {
    let asks = "<body><script>function ask() { return [crypto.subtle.digest('SHA-256', new Uint8Array(1)), navigator.clipboard.readText(), navigator.clipboard.read()]; }</script>";
    for fate in [Fate::Stays, Fate::Removed, Fate::Navigated] {
        let clip = Arc::new(HeldClipboard { held: MemoryClipboardHost::new(ClipboardPayload::text("held")), open: AtomicBool::new(false) });
        let network = Network::new(&[("https://home.test/f", &[HTML], asks), ("https://ask.test/f", &[HTML], ASK)]);
        let config = RuntimeConfig { clipboard_host: Some(clip.clone()), clipboard_read_policy: ClipboardReadPolicy::AllowAllForTests, ..Default::default() };
        let mut tab = Tab::over(&network, config, "https://home.test/", LISTEN);
        tab.click();
        ask_before(&mut tab, &network, fate, "for (const asked of f.contentWindow.ask()) asked.then(v => heard.push(`settled ${v instanceof f.contentWindow.Object}`), e => heard.push(`failed ${e.name}`))");
        clip.open.store(true, Ordering::SeqCst);
        // The page's own come after the frame's.
        assert_eq!(tab.run("for (let n = 0; n < 4; n++) await crypto.subtle.digest('SHA-256', new Uint8Array(1)); return navigator.clipboard.readText()"), "held");
        let heard = tab.eval("heard.sort().join()");
        assert_eq!(heard, match fate { Fate::Stays => "settled false,settled true,settled true", Fate::Removed => "", Fate::Navigated => "ready" }, "{fate:?}");
    }
}

#[test]
fn workers_and_windows_go_by_the_document_that_opens_them() {
    let network = Network::new(&[
        ("https://ask.test/f", &[HTML], ASK), ("https://ask.test/w.js", &[JS], "postMessage(location.origin)"), ("https://home.test/w.js", &[JS], "postMessage(location.origin)"),
        ("https://home.test/outer", &[HTML], "<iframe src=inner></iframe>"), ("https://home.test/inner", &[HTML], "<script>top.postMessage(String(open('about:blank') !== null), '*')</script>"),
    ]);
    let mut tab = Tab::over(&network, RuntimeConfig::default(), "https://home.test/", "<body>");
    tab.page.set_hosted_popups(true);
    let worker = |url: &str| format!("const w = new Worker('{url}'); return new Promise(done => {{ w.onmessage = e => done(e.data); w.onerror = () => done('error'); }})");
    assert_eq!(tab.run(&worker("w.js")), "https://home.test");
    let asked = || network.0.requests().iter().filter(|r| r.url.to_string() == "https://home.test/w.js").count();
    let before = asked();
    assert_eq!(ask_frame(&mut tab, "", &worker("https://home.test/w.js")), "error");
    assert_eq!(asked(), before, "the refused script is never asked for");
    assert_eq!(ask_frame(&mut tab, "", &worker("w.js")), "https://ask.test");

    // The inner frame has no sandbox of its own: that of the frame around it holds.
    for (sandbox, opens) in [("allow-scripts", "false"), ("allow-scripts allow-popups", "true")] {
        assert_eq!(tab.run(&format!("document.querySelector('iframe')?.remove(); const told = new Promise(r => onmessage = e => r(e.data));
            document.body.insertAdjacentHTML('beforeend', `<iframe sandbox='{sandbox}' src=outer></iframe>`); return told")), opens, "{sandbox}");
    }
}

#[cfg(feature = "rtc")]
mod capture {
    use super::*;
    use makepad_web_runtime::{ActiveCaptureState, MediaDeviceHost, MediaDeviceKind, PermissionScope, RawMediaDeviceInfo};
    use makepad_web_types::rtc::{
        AudioCaptureHandle, AudioCaptureParams, CapturedAudioChunk, CapturedVideoFrame, DisplayCapture, LiveAudioOutputSink, MediaDeviceCapabilities, MediaDeviceError,
        VideoCaptureHandle, VideoCaptureParams,
    };
    use std::collections::HashMap;

    #[derive(Default)]
    struct Devices { grants: Mutex<HashMap<(String, MediaDeviceKind), PermissionScope>>, live: Arc<AtomicUsize>, opened: AtomicUsize }

    /// A camera or a microphone that counts among the live ones until it stops.
    struct Open(Arc<AtomicUsize>);
    impl Open {
        fn new(devices: &Devices) -> Box<Self> {
            devices.opened.fetch_add(1, Ordering::SeqCst);
            devices.live.fetch_add(1, Ordering::SeqCst);
            Box::new(Self(devices.live.clone()))
        }
        fn end(&self) { let _ = self.0.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)); }
    }
    impl VideoCaptureHandle for Open {
        fn actual_settings(&self) -> (u32, u32, u32) { (64, 48, 30) }
        fn poll_latest_frame(&self) -> Option<CapturedVideoFrame> { None }
        fn apply_constraints(&self, _: &VideoCaptureParams) -> Result<(u32, u32, u32), String> { Ok((64, 48, 30)) }
        fn stop(&self) { self.end(); }
    }
    impl AudioCaptureHandle for Open {
        fn actual_settings(&self) -> (u32, u8, bool) { (48_000, 1, true) }
        fn drain_chunks(&self, _: &mut Vec<CapturedAudioChunk>) {}
        fn stop(&self) { self.end(); }
    }

    impl MediaDeviceHost for Devices {
        fn enumerate_raw_devices(&self) -> Vec<RawMediaDeviceInfo> {
            [MediaDeviceKind::VideoInput, MediaDeviceKind::AudioInput].map(|kind| RawMediaDeviceInfo {
                raw_device_id: "raw".into(), raw_group_id: "group".into(), kind, label: "Device".into(), is_default: true, capabilities: MediaDeviceCapabilities::default(),
            }).into()
        }
        fn cached_permission(&self, origin: &str, kind: MediaDeviceKind) -> Option<PermissionScope> { self.grants.lock().unwrap().get(&(origin.to_owned(), kind)).copied() }
        fn set_origin_permission(&self, origin: &str, kind: MediaDeviceKind, scope: PermissionScope) { self.grants.lock().unwrap().insert((origin.to_owned(), kind), scope); }
        fn open_video_capture(&self, _: &VideoCaptureParams, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn VideoCaptureHandle>, String> { Ok(Open::new(self)) }
        fn open_audio_capture(&self, _: &AudioCaptureParams, _: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn AudioCaptureHandle>, String> { Ok(Open::new(self)) }
        fn open_display_capture(&self, _: &VideoCaptureParams, _: Option<&AudioCaptureParams>, _: Arc<dyn Fn() + Send + Sync>) -> Result<DisplayCapture, MediaDeviceError> { Err(MediaDeviceError::NotAllowed) }
        fn open_audio_output(&self) -> Option<Box<dyn LiveAudioOutputSink>> { None }
        fn on_capture_state_changed(&self, _: ActiveCaptureState) {}
    }

    /// The prompts so far: their ids, and the origins they ask about.
    fn prompts(tab: &Tab) -> Vec<(u64, String)> {
        tab.log.iter().filter_map(|e| match e {
            RuntimeEvent::MediaPermissionPrompt { request_id, origin, .. } => Some((*request_id, origin.clone())),
            _ => None,
        }).collect()
    }

    #[test]
    fn the_camera_asks_the_frame_s_own_permissions() {
        let devices = Arc::new(Devices::default());
        for kind in [MediaDeviceKind::VideoInput, MediaDeviceKind::AudioInput] { devices.set_origin_permission("https://home.test", kind, PermissionScope::AllowOrigin); }
        let network = Network::new(&[("https://ask.test/f", &[HTML], ASK)]);
        let mut tab = Tab::over(&network, RuntimeConfig { media_device_host: Some(devices.clone()), ..Default::default() }, "https://home.test/", "<body>");
        let camera = "const s = await navigator.mediaDevices.getUserMedia({ video: true }); globalThis.s = s; return [s instanceof MediaStream, s.getTracks()[0] instanceof MediaStreamTrack, s.getTracks().length]";
        assert_eq!(tab.run(camera), "true,true,1", "the page has its grant");
        tab.eval("s.getTracks()[0].stop(); 0");
        assert_eq!((devices.opened.swap(0, Ordering::SeqCst), devices.live.load(Ordering::SeqCst)), (1, 0));
        // Without `allow`, the page's grant is nothing to the frame: it is not even asked about.
        for constraints in ["{ video: true }", "{ audio: true }", "{ video: true, audio: true }"] {
            assert_eq!(ask_frame(&mut tab, "", &format!("return navigator.mediaDevices.getUserMedia({constraints})")), "NotAllowedError", "{constraints}");
        }
        assert_eq!(ask_frame(&mut tab, "allow=microphone", camera), "NotAllowedError", "one is not the other");
        assert_eq!(ask_frame(&mut tab, "", "return (await navigator.mediaDevices.enumerateDevices()).length"), "0");
        assert_eq!((devices.opened.load(Ordering::SeqCst), prompts(&tab)), (0, Vec::new()));

        // With it, the user is asked about the frame's origin, whose answer counts for it alone.
        assert_eq!(ask_frame(&mut tab, "allow=camera", "return (await navigator.mediaDevices.enumerateDevices()).map(d => [d.kind, d.label, d instanceof MediaDeviceInfo])"), "videoinput,,true");
        for (answer, said) in [(PermissionScope::Denied, "NotAllowedError"), (PermissionScope::AllowOnce, "true,true,1")] {
            devices.grants.lock().unwrap().remove(&("https://ask.test".into(), MediaDeviceKind::VideoInput));
            tab.log.clear();
            tab.eval(&format!("document.querySelector('iframe')?.remove(); heard = [];
                onmessage = e => {{ heard.push(e.data); if (e.data === 'ready') e.source.postMessage({camera:?}, '*'); }};
                document.body.insertAdjacentHTML('beforeend', `<iframe src='https://ask.test/f' allow='camera'></iframe>`); 0"));
            let deadline = Instant::now() + WAIT;
            while prompts(&tab).is_empty() && Instant::now() < deadline { tab.turn(Duration::from_millis(5)); }
            let asked = prompts(&tab);
            assert_eq!(asked.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), ["https://ask.test"]);
            tab.send(PageCommand::MediaPermissionDecision { request_id: asked[0].0, audio: PermissionScope::Denied, video: answer });
            tab.until("heard.length === 2");
            assert_eq!(tab.eval("heard[1]"), said);
        }
        assert_eq!(devices.live.load(Ordering::SeqCst), 1);

        // Nothing can stop the camera of a frame that is gone, so it ends with it.
        tab.eval("document.querySelector('iframe').remove(); 0");
        let deadline = Instant::now() + WAIT;
        while devices.live.load(Ordering::SeqCst) != 0 && Instant::now() < deadline { tab.turn(Duration::from_millis(5)); }
        assert_eq!(devices.live.load(Ordering::SeqCst), 0);
    }

    const CAMERA: &str = "<body><script>function camera() { return navigator.mediaDevices.getUserMedia({ video: true }); }</script>";
    const ONCE: PermissionScope = PermissionScope::AllowOnce;

    #[test]
    fn a_gone_frame_gets_no_camera() {
        for fate in [Fate::Stays, Fate::Removed, Fate::Navigated] {
            let devices = Arc::new(Devices::default());
            let network = Network::new(&[("https://home.test/f", &[HTML], CAMERA), ("https://ask.test/f", &[HTML], ASK)]);
            let mut tab = Tab::over(&network, RuntimeConfig { media_device_host: Some(devices.clone()), ..Default::default() }, "https://home.test/", LISTEN);
            let ready = if fate == Fate::Navigated { ",ready" } else { "" };
            let answer = |tab: &mut Tab, scope| {
                let asked = prompts(tab);
                tab.log.clear();
                assert_eq!(asked.iter().map(|p| p.1.as_str()).collect::<Vec<_>>(), ["https://home.test"], "{fate:?}");
                tab.send(PageCommand::MediaPermissionDecision { request_id: asked[0].0, audio: PermissionScope::Denied, video: scope });
                for _ in 0..4 { tab.turn(Duration::from_millis(2)); }
            };

            // The answer to a question whose asker is gone opens nothing and settles nothing.
            ask_before(&mut tab, &network, fate, "heard.push('asked'); f.contentWindow.camera().then(s => { globalThis.s = s; heard.push('settled'); }, e => heard.push(e.name))");
            answer(&mut tab, ONCE);
            if fate == Fate::Stays {
                assert_eq!((tab.eval("heard.join()").as_str(), devices.opened.load(Ordering::SeqCst)), ("asked,settled", 1));
                tab.eval("s.getTracks()[0].stop(); 0");
            } else {
                assert_eq!((tab.eval("heard.join()"), devices.opened.load(Ordering::SeqCst)), (format!("asked{ready}"), 0), "{fate:?}");
                // It was for that document alone: the next one is asked about again.
                tab.eval("navigator.mediaDevices.getUserMedia({ video: true }).then(s => s.getTracks()[0].stop()); 0");
                answer(&mut tab, ONCE);
            }
        }
    }

    #[test]
    fn a_lasting_answer_counts_without_the_frame_that_asked() {
        for scope in [PermissionScope::Denied, PermissionScope::AllowOrigin] {
            let devices = Arc::new(Devices::default());
            let network = Network::new(&[("https://home.test/f", &[HTML], CAMERA)]);
            let mut tab = Tab::over(&network, RuntimeConfig { media_device_host: Some(devices.clone()), ..Default::default() }, "https://home.test/", LISTEN);
            ask_before(&mut tab, &network, Fate::Removed, "f.contentWindow.camera()");
            let request_id = prompts(&tab)[0].0;
            tab.send(PageCommand::MediaPermissionDecision { request_id, audio: PermissionScope::Denied, video: scope });
            assert_eq!((devices.cached_permission("https://home.test", MediaDeviceKind::VideoInput), devices.opened.load(Ordering::SeqCst)), (Some(scope), 0));
            // A page cannot ask until the user tires of saying no.
            assert_eq!(tab.run("return navigator.mediaDevices.getUserMedia({ video: true }).then(() => 'opened', e => e.name)"), if scope.is_granted() { "opened" } else { "NotAllowedError" });
            assert_eq!(prompts(&tab).len(), 1);
        }
    }

    #[test]
    fn the_end_of_a_gone_frame_s_track_is_told_to_nobody() {
        for fate in [Fate::Stays, Fate::Removed, Fate::Navigated] {
            let devices = Arc::new(Devices::default());
            devices.set_origin_permission("https://home.test", MediaDeviceKind::VideoInput, PermissionScope::AllowOrigin);
            let network = Network::new(&[("https://home.test/f", &[HTML], CAMERA), ("https://ask.test/f", &[HTML], ASK)]);
            let mut tab = Tab::over(&network, RuntimeConfig { media_device_host: Some(devices.clone()), ..Default::default() }, "https://home.test/", LISTEN);
            tab.run("globalThis.f = document.createElement('iframe'); f.src = 'https://home.test/f'; const loaded = new Promise(r => f.onload = r); document.body.append(f); await loaded;
                globalThis.track = (await f.contentWindow.camera()).getTracks()[0]; track.onended = e => heard.push(`ended ${e instanceof f.contentWindow.Event}`); return 0");
            assert_eq!(devices.live.load(Ordering::SeqCst), 1);
            match fate {
                Fate::Stays => { tab.send(PageCommand::RevokeMediaCapture { camera: true, mic: false }); }
                Fate::Removed => { tab.eval("f.remove(); 0"); }
                Fate::Navigated => { tab.eval("f.src = 'https://ask.test/f'; 0"); }
            }
            tab.until("track.readyState === 'ended'");
            for _ in 0..4 { tab.turn(Duration::from_millis(2)); }
            assert_eq!(devices.live.load(Ordering::SeqCst), 0);
            assert_eq!(tab.eval("heard.join()"), match fate { Fate::Stays => "ended true", Fate::Removed => "", Fate::Navigated => "ready" }, "{fate:?}");
        }
    }

    #[test]
    fn taking_one_device_back_leaves_the_other_known() {
        let devices = Arc::new(Devices::default());
        let grant = |kind| devices.cached_permission("https://ask.test", kind);
        let (camera, microphone) = (MediaDeviceKind::VideoInput, MediaDeviceKind::AudioInput);
        let network = Network::new(&[("https://ask.test/f", &[HTML], ASK)]);
        for first_camera in [true, false] {
            for kind in [camera, microphone] { devices.set_origin_permission("https://ask.test", kind, PermissionScope::AllowOrigin); }
            let mut tab = Tab::over(&network, RuntimeConfig { media_device_host: Some(devices.clone()), ..Default::default() }, "https://home.test/", "<body>");
            assert_eq!(ask_frame(&mut tab, "allow='camera; microphone'", "globalThis.s = await navigator.mediaDevices.getUserMedia({ video: true, audio: true }); return s.getTracks().length"), "2");
            let (first, second) = if first_camera { (camera, microphone) } else { (microphone, camera) };
            tab.send(PageCommand::RevokeMediaCapture { camera: first_camera, mic: !first_camera });
            assert_eq!((grant(first), grant(second), devices.live.load(Ordering::SeqCst)), (Some(PermissionScope::Denied), Some(PermissionScope::AllowOrigin), 1));
            tab.send(PageCommand::RevokeMediaCapture { camera: !first_camera, mic: first_camera });
            assert_eq!((grant(second), devices.live.load(Ordering::SeqCst)), (Some(PermissionScope::Denied), 0));
        }
    }
}

// ----- key derivation -----

/// Derives a key with the Argon2id `settings`.
fn argon2(settings: &str) -> String {
    format!("const key = await crypto.subtle.importKey('raw-secret', new Uint8Array(16), 'Argon2id', false, ['deriveBits']);
        const bits = await crypto.subtle.deriveBits({{ name: 'Argon2id', nonce: new Uint8Array(16), parallelism: 1, {settings} }}, key, 256);
        return [bits.byteLength, bits instanceof ArrayBuffer]")
}

#[test]
fn argon2_has_a_ceiling() {
    let mut tab = Tab::over(&Network::new(&[]), RuntimeConfig::default(), "https://home.test/", "<body>");
    for settings in ["memory: 2097152, passes: 1", "memory: 65537, passes: 1", "memory: 4294967295, passes: 4294967295", "memory: 64, passes: 101"] {
        assert!(tab.run(&argon2(settings)).starts_with("threw OperationError"), "{settings}");
        // The second time, so that a JIT compiling the refusal is not counted as work.
        let began = Instant::now();
        assert!(tab.run(&argon2(settings)).starts_with("threw OperationError"), "{settings}");
        assert!(began.elapsed() < Duration::from_secs(1), "{settings}: refused before any work");
    }
    assert_eq!(tab.run(&argon2("memory: 64, passes: 3")), "32,true");
    let mut small = Tab::over(&Network::new(&[]), RuntimeConfig { max_argon2_memory_kib: 32, ..Default::default() }, "https://home.test/", "<body>");
    assert!(small.run(&argon2("memory: 64, passes: 3")).starts_with("threw OperationError"), "the embedder may set less");
}

#[test]
fn subtle_crypto_is_for_secure_frames() {
    let network = Network::new(&[("https://ask.test/f", &[HTML], ASK), ("http://plain.test/f", &[HTML], ASK)]);
    let mut tab = Tab::over(&network, RuntimeConfig::default(), "http://localhost/", "<body>");
    let digest = "const d = await crypto.subtle.digest('SHA-256', new Uint8Array(1)); return [isSecureContext, d instanceof ArrayBuffer, d.byteLength, typeof SubtleCrypto]";
    assert_eq!(tab.run(digest), "true,true,32,function");
    assert_eq!(ask_frame(&mut tab, "", digest), "true,true,32,function");
    let plain = "return [isSecureContext, typeof crypto.getRandomValues, typeof crypto.subtle, 'subtle' in crypto, typeof SubtleCrypto, typeof CryptoKey]";
    let answer = tab.run(&format!("document.querySelector('iframe').remove(); const next = () => new Promise(r => onmessage = e => r(e.data));
        const ready = next(); document.body.insertAdjacentHTML('beforeend', `<iframe src='http://plain.test/f'></iframe>`); await ready;
        const answer = next(); document.querySelector('iframe').contentWindow.postMessage({plain:?}, '*'); return answer"));
    assert_eq!(answer, "false,function,undefined,false,undefined,undefined");
}
