#![forbid(unsafe_code)]
//! The browser's identity under its profiles (`navigator.userAgentData`,
//! `window.chrome`, the engine's own `Intl`), WebSockets through a page's own dial, `CloseEvent`
//! attributes, popup documents loading as top-level documents, and script-clicked `javascript:` links.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url, WsError, WsStream, WsTransport};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const BRANDS: &str = r#"[{"brand":"Chromium","version":"158"},{"brand":"Not.A/Brand","version":"24"},{"brand":"Google Chrome","version":"158"}]"#;

/// Every request's path and `Sec-Fetch-Dest`; every page is an empty document.
#[derive(Clone, Default)]
struct Server(Arc<Mutex<Vec<(String, String)>>>);

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let dest = req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("sec-fetch-dest")).map_or("", |(_, v)| v);
        self.0.lock().unwrap().push((req.url.path().to_string(), dest.to_string()));
        let mut res = RawHttpResponse::new(200, b"<!doctype html><body></body>");
        res.headers.push(("Content-Type".into(), "text/html".into()));
        Ok(res)
    }
}

fn page_at(url: &str, config: RuntimeConfig, server: Server) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 200.), config, server);
    page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "{value} while evaluating {source}");
            Some(value)
        }
        _ => None,
    });
    value.expect("eval result")
}

fn wait_for(page: &mut PageSession, source: &str, expected: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let seen = eval(page, source);
        if seen == expected { return; }
        assert!(Instant::now() < deadline, "{source} is {seen}, not {expected}");
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(20));
    }
}

#[test]
fn the_mac_profile_is_chrome_with_its_client_hints() {
    let arch = if cfg!(all(target_vendor = "apple", target_arch = "x86_64")) { "x86" } else { "arm" };
    let mut page = page_at("https://page.test/", RuntimeConfig::chromium_macos(), Server::default());
    assert_eq!(eval(&mut page, "navigator.userAgent.includes(' Chrome/158.0.0.0 ') + ':' + navigator.vendor"), "true:Google Inc.");
    assert_eq!(eval(&mut page, "JSON.stringify(navigator.userAgentData)"),
        format!(r#"{{"brands":{BRANDS},"mobile":false,"platform":"macOS"}}"#));
    assert_eq!(eval(&mut page, "Object.isFrozen(navigator.userAgentData.brands) + ':' + navigator.userAgentData.mobile"), "true:false");
    // The low-entropy values always come back; known hints in lexicographic order; others are ignored.
    eval(&mut page, "navigator.userAgentData.getHighEntropyValues(['wow64', 'fullVersionList', 'architecture', 'nonsense'])\
        .then(v => globalThis.high = JSON.stringify(v))");
    wait_for(&mut page, "String(globalThis.high)", &format!(
        r#"{{"architecture":"{arch}","brands":{BRANDS},"fullVersionList":[{{"brand":"Chromium","version":"158.0.8127.108"}},{{"brand":"Not.A/Brand","version":"24.0.0.0"}},{{"brand":"Google Chrome","version":"158.0.8127.108"}}],"mobile":false,"platform":"macOS","wow64":false}}"#));
    eval(&mut page, "navigator.userAgentData.getHighEntropyValues(5).catch(e => globalThis.bad = e.name)");
    wait_for(&mut page, "String(globalThis.bad)", "TypeError");
    let illegal = "try { Object.getOwnPropertyDescriptor(NavigatorUAData.prototype, 'platform').get.call({}); 'read' } catch (e) { e.name }";
    assert_eq!(eval(&mut page, illegal), "TypeError");
    // `window.chrome` without extension APIs.
    assert_eq!(eval(&mut page, "Object.keys(chrome).join() + ':' + ('runtime' in chrome) + ':' + chrome.app.isInstalled"),
        "loadTimes,csi,app:false:false");
    assert_eq!(eval(&mut page, "typeof chrome.loadTimes().requestTime + ':' + chrome.app.runningState() + ':' + typeof chrome.csi().startE"),
        "number:cannot_run:number");
}

const IDENTITY: &str = "[navigator.userAgent, navigator.appVersion === navigator.userAgent.slice(8), navigator.platform, \
    navigator.vendor, navigator.userAgentData.platform, navigator.userAgentData.brands.map(b => b.brand).join('+'), typeof chrome].join('|')";

/// The system this test runs on, as `navigator.platform` and the client hints name it.
fn host() -> (&'static str, &'static str) {
    if cfg!(target_vendor = "apple") { ("MacIntel", "macOS") } else if cfg!(windows) { ("Win32", "Windows") }
    else if cfg!(target_arch = "aarch64") { ("Linux aarch64", "Linux") } else { ("Linux x86_64", "Linux") }
}

#[test]
fn the_default_profile_names_the_system_it_runs_on() {
    let (platform, hint) = host();
    let mut page = page_at("https://page.test/", RuntimeConfig::default(), Server::default());
    assert_eq!(eval(&mut page, IDENTITY), format!("{}|true|{platform}|Google Inc.|{hint}|Chromium+Not.A/Brand+Makepad|object",
        makepad_web_net::BROWSER_USER_AGENT));
    assert!(makepad_web_net::BROWSER_USER_AGENT.ends_with(") Makepad/Browser AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36"));
}

#[test]
fn the_makepad_profile_gives_its_own_name() {
    let (platform, hint) = host();
    let config = RuntimeConfig::makepad();
    let agent = config.user_agent.clone();
    assert!(agent.contains(" Makepad/") && !agent.contains("Chrome") && !agent.contains("Safari"), "{agent}");
    let mut page = page_at("https://page.test/", config, Server::default());
    assert_eq!(eval(&mut page, IDENTITY), format!("{agent}|true|{platform}||{hint}|Not.A/Brand+Makepad|undefined"));
}

/// This machine's processors, in the steps every page is told them in.
#[test]
fn hardware_concurrency_is_this_machines_in_common_steps() {
    let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut page = page_at("https://page.test/", RuntimeConfig::default(), Server::default());
    let step = match processors { 0..=3 => "2", 4..=5 => "4", 6..=7 => "6", 8..=11 => "8", 12..=15 => "12", _ => "16" };
    assert_eq!(eval(&mut page, "navigator.hardwareConcurrency"), step, "for {processors}");
    let config = RuntimeConfig { deterministic_clock: true, ..RuntimeConfig::default() };
    let mut page = page_at("https://page.test/", config, Server::default());
    assert_eq!(eval(&mut page, "navigator.hardwareConcurrency"), "8", "the same on every machine");
}

#[test]
fn client_hints_stay_out_of_insecure_contexts_and_safari() {
    let mut insecure = page_at("http://page.test/", RuntimeConfig::default(), Server::default());
    assert_eq!(eval(&mut insecure, "('userAgentData' in navigator) + ':' + typeof chrome"), "false:object");
    let mut safari = page_at("https://page.test/", RuntimeConfig::safari_macos(), Server::default());
    assert_eq!(eval(&mut safari, "('userAgentData' in navigator) + ':' + typeof chrome + ':' + navigator.vendor"),
        "false:undefined:Apple Computer, Inc.");
}

#[test]
fn intl_is_the_engines_own() {
    let mut page = page_at("https://page.test/", RuntimeConfig::default(), Server::default());
    assert_eq!(eval(&mut page, "typeof Intl.DateTimeFormat.prototype.formatToParts + ':' + new Intl.DateTimeFormat().resolvedOptions().locale"),
        "function:en-US");
    assert_eq!(eval(&mut page, "new Intl.DateTimeFormat('en-US', { timeZone: 'UTC' }).format(new Date(Date.UTC(2020, 1, 3)))"), "2/3/2020");
}

#[test]
fn close_events_report_through_their_prototype() {
    let mut page = page_at("https://page.test/", RuntimeConfig::default(), Server::default());
    assert_eq!(eval(&mut page, "let e = new CloseEvent('close', { code: 65537, reason: 'gone', wasClean: 1 }); \
        [e.code, e.reason, e.wasClean, e.hasOwnProperty('code'), typeof Object.getOwnPropertyDescriptor(CloseEvent.prototype, 'wasClean').get].join()"),
        "1,gone,true,false,function");
    assert_eq!(eval(&mut page, "let d = new CloseEvent('close'); [d.code, d.reason, d.wasClean].join()"), "0,,false");
    let illegal = "try { Object.getOwnPropertyDescriptor(CloseEvent.prototype, 'code').get.call(new Event('close')); 'read' } catch (e) { e.name }";
    assert_eq!(eval(&mut page, illegal), "TypeError");
}

/// A dial that records where it was asked to go and what was written, then ends the stream.
#[derive(Clone, Default)]
struct Dial {
    urls: Arc<Mutex<Vec<String>>>,
    written: Arc<Mutex<Vec<u8>>>,
}

struct Capture(Arc<Mutex<Vec<u8>>>);

impl Read for Capture {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> { Ok(0) }
}
impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}
impl WsStream for Capture {
    fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> { Ok(()) }
    fn shutdown(&mut self) {}
}
impl WsTransport for Dial {
    fn connect(&self, url: &Url, _: Duration) -> Result<Box<dyn WsStream>, WsError> {
        self.urls.lock().unwrap().push(url.to_string());
        Ok(Box::new(Capture(self.written.clone())))
    }
}

#[test]
fn websockets_dial_through_the_pages_transport_as_this_browser() {
    let dial = Dial::default();
    let config = RuntimeConfig { ws_transport: Some(Arc::new(dial.clone())), ..RuntimeConfig::default() };
    let mut page = page_at("https://page.test/", config, Server::default());
    eval(&mut page, "let ws = new WebSocket('wss://socket.test/echo'); \
        ws.onclose = e => globalThis.ended = [e.code, e.wasClean, e instanceof CloseEvent].join()");
    wait_for(&mut page, "String(globalThis.ended)", "1006,false,true");
    assert_eq!(*dial.urls.lock().unwrap(), ["wss://socket.test/echo"]);
    let handshake = String::from_utf8_lossy(&dial.written.lock().unwrap()).to_string();
    let user_agent = handshake.lines().find_map(|l| l.strip_prefix("User-Agent: ")).unwrap_or_default().to_string();
    assert_eq!(user_agent, makepad_web_net::BROWSER_USER_AGENT, "{handshake}");
}

#[test]
fn a_websocket_follows_the_wire_profile_under_any_name() {
    for (config, compresses) in [(RuntimeConfig::makepad(), true), (RuntimeConfig::safari_macos(), false)] {
        let dial = Dial::default();
        let agent = config.user_agent.clone();
        let config = RuntimeConfig { ws_transport: Some(Arc::new(dial.clone())), ..config };
        let mut page = page_at("https://page.test/", config, Server::default());
        eval(&mut page, "new WebSocket('wss://socket.test/echo').onclose = () => globalThis.ended = 1");
        wait_for(&mut page, "String(globalThis.ended)", "1");
        let handshake = String::from_utf8_lossy(&dial.written.lock().unwrap()).to_string();
        assert!(handshake.contains(&format!("\r\nUser-Agent: {agent}\r\n")), "{handshake}");
        assert_eq!(handshake.contains("\r\nSec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n"), compresses, "{handshake}");
    }
}

fn thrown(page: &mut PageSession, source: &str) -> String {
    eval(page, &format!("try {{ {source}; 'returned' }} catch (e) {{ e.name }}"))
}

#[test]
fn websocket_arguments_follow_their_idl_and_a_blocked_port_fails_the_connection() {
    let dial = Dial::default();
    let config = RuntimeConfig { ws_transport: Some(Arc::new(dial.clone())), ..RuntimeConfig::default() };
    let mut page = page_at("https://page.test/", config, Server::default());
    assert_eq!(thrown(&mut page, "new WebSocket('wss://socket.test/', ['a', 'A'])"), "SyntaxError");
    assert_eq!(thrown(&mut page, "new WebSocket('wss://socket.test/', { targetAddressSpace: 'private' })"), "TypeError");
    // An option bag; a handler that is an object without a call is kept, and never called.
    assert_eq!(eval(&mut page, "let w = new WebSocket('wss://socket.test/', { protocols: ['x'], targetAddressSpace: 'loopback' }); \
        w.addEventListener('close', () => globalThis.dialled = w.readyState); \
        const handler = { handleEvent() { globalThis.called = 1 } }; w.onclose = handler; w.onclose === handler"), "true");
    assert_eq!(thrown(&mut page, "w.send()"), "TypeError");
    assert_eq!(thrown(&mut page, "w.close(2 ** 16 + 1000)"), "InvalidAccessError");
    // A blocked port: no exception, then `error` on a closed socket, then `close`.
    eval(&mut page, "let b = new WebSocket('wss://socket.test:25/'); b.onerror = () => globalThis.state = b.readyState; \
        b.onclose = e => globalThis.blocked = [globalThis.state, e.code, e.wasClean].join()");
    wait_for(&mut page, "String(globalThis.blocked)", "3,1006,false");
    wait_for(&mut page, "String(globalThis.dialled)", "3");
    assert_eq!(eval(&mut page, "String(globalThis.called)"), "undefined");
    assert_eq!(*dial.urls.lock().unwrap(), ["wss://socket.test/"]);
}

#[test]
fn a_popup_document_loads_as_a_top_level_document() {
    let server = Server::default();
    let mut page = PageSession::with_transport(Size::new(400., 200.), RuntimeConfig::default(), server.clone());
    page.set_hosted_popups(true);
    page.handle_command(PageCommand::Navigate { url: "https://page.test/".into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    eval(&mut page, "globalThis.popup = window.open('/popup.html')");
    let deadline = Instant::now() + WAIT;
    while !server.0.lock().unwrap().iter().any(|(path, _)| path == "/popup.html") && Instant::now() < deadline {
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(20));
    }
    let seen = server.0.lock().unwrap().clone();
    assert!(seen.contains(&("/popup.html".to_string(), "document".to_string())), "{seen:?}");
}

#[test]
fn script_clicked_javascript_links_run_their_parsed_url_in_a_later_task() {
    let mut page = page_at("https://page.test/", RuntimeConfig::default(), Server::default());
    // An invalid port fails to parse; dot segments resolve; a newline in the scheme drops out.
    assert_eq!(eval(&mut page, "let a = document.body.appendChild(document.createElement('a')); globalThis.log = []; \
        for (const href of ['javascript://test:test/%0alog.push(0)', 'javascript://host/1%0a//../0/;log.push(1);/%0alog.push(2);/..///', \
        'java\\nscript:log.push(3)']) { a.href = href; a.click(); } log.join()"), "");
    wait_for(&mut page, "log.join()", "1,3");
}
