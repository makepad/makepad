#![forbid(unsafe_code)]
//! Neither the HTML nor the first script can end until the test lets it.
use makepad_web_net::{BodyWriter, CancelToken, ConnectionHint, IncomingBody, NetError, NetLimits, NetTransport,
    RawHttpRequest, RawHttpResponse, StreamHead, StreamRequest, StreamResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{DisplayList, FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(2);

type Fields = makepad_web_net::Headers;

struct Origin {
    html: mpsc::Sender<(BodyWriter, CancelToken)>,
    gate: Mutex<mpsc::Receiver<()>>,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
    wake: mpsc::Sender<()>,
    hints: mpsc::Sender<(String, ConnectionHint, CancelToken)>,
    interrupted: mpsc::Sender<()>,
    content_type: &'static str,
    coding: Option<&'static str>,
    /// The 103 fields each path answers ahead of its response.
    early: Vec<(&'static str, Fields)>,
    /// More fields of the document's answer.
    head: Fields,
}

impl NetTransport for Origin {
    fn warm_connection(&self, url: &makepad_web_net::Url, kind: ConnectionHint, _: &NetLimits, cancel: &CancelToken) -> Result<(), NetError> {
        self.hints.send((url.origin().to_string(), kind, cancel.clone())).unwrap();
        Ok(())
    }

    fn round_trip_stream(&self, mut req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        if let Some(hints) = req.on_early_hints.take() {
            self.early.iter().filter(|(path, _)| *path == req.url.path()).for_each(|(_, fields)| hints(fields));
        }
        if req.url.path() == "/moved" {
            self.gate.lock().unwrap().recv_timeout(WAIT).map_err(|_| NetError::Aborted)?;
            let (writer, body) = IncomingBody::pipe(req.window, cancel)?;
            writer.finish(Vec::new())?;
            let headers = vec![("Location".into(), "https://site.test/page".into())];
            return Ok(StreamResponse { head: StreamHead { status: 302, status_text: None, headers, peer_ip: None }, body });
        }
        if req.url.path() == "/lib/retry.txt" {
            let (mut writer, body) = IncomingBody::pipe(req.window, cancel)?;
            let response = self.round_trip(&RawHttpRequest {
                url: req.url, method: req.method, headers: req.headers, body: Vec::new(),
            }, &req.limits)?;
            writer.write(&response.body)?;
            writer.finish(Vec::new())?;
            let head = StreamHead { status: response.status, headers: response.headers, status_text: None, peer_ip: None };
            return Ok(StreamResponse { head, body });
        }
        let held = req.url.path() == "/held";
        assert!(held || req.url.path() == "/page");
        let (writer, body) = IncomingBody::pipe(req.window, cancel.clone())?;
        self.html.send((writer, cancel)).unwrap();
        if held { self.gate.lock().unwrap().recv_timeout(WAIT).map_err(|_| NetError::Aborted)?; }
        let mut headers = vec![
            ("Content-Type".into(), self.content_type.into()),
            ("Content-Security-Policy".into(), "script-src 'self' 'nonce-test'; base-uri 'self'".into()),
        ];
        if let Some(coding) = self.coding { headers.push(("Content-Encoding".into(), coding.into())); }
        headers.extend(self.head.iter().cloned());
        Ok(StreamResponse { head: StreamHead { status: 200, status_text: None, headers, peer_ip: None }, body })
    }

    fn round_trip_cancellable(&self, req: &RawHttpRequest, limits: &NetLimits, cancel: &CancelToken)
        -> Result<(RawHttpResponse, makepad_web_net::ResponseMetadata), NetError> {
        if !matches!(req.url.path(), "/lib/hang.js" | "/lib/hang.svg") { return self.round_trip_with_metadata(req, limits); }
        let (abort, stop) = mpsc::channel();
        let _guard = cancel.on_cancel(move || { let _ = abort.send(()); });
        self.requests.lock().unwrap().push(req.clone());
        let _ = self.wake.send(());
        if stop.recv_timeout(WAIT).is_ok() { let _ = self.interrupted.send(()); }
        Err(NetError::Aborted)
    }

    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let path = req.url.path();
        if path == "/favicon.ico" { return Err(NetError::NoMockRoute); }
        self.requests.lock().unwrap().push(req.clone());
        let _ = self.wake.send(());
        let (kind, body) = match path {
            "/lib/block.js" => {
                self.gate.lock().unwrap().recv_timeout(WAIT).map_err(|_| NetError::Aborted)?;
                ("text/javascript", "var order = 'A'")
            }
            "/lib/after.js" => ("text/javascript", "order += 'B'"),
            "/lib/child.mjs" => ("text/javascript", "export const message = 'M'"),
            "/lib/retry.txt" => {
                if self.requests.lock().unwrap().iter().filter(|r| r.url.path() == path).count() == 1 {
                    return Ok(RawHttpResponse::new(404, "missing"));
                }
                ("text/plain", "retried")
            }
            "/lib/bad.js" => ("text/javascript", "order += 'X'"),
            "/lib/slow.css" => {
                self.gate.lock().unwrap().recv_timeout(WAIT).map_err(|_| NetError::Aborted)?;
                ("text/css", "p { color: red }")
            }
            "/lib/site.css" => ("text/css", "p { color: rgb(1, 2, 3) }"),
            p if p.starts_with("/lib/slow-image-") => {
                self.gate.lock().unwrap().recv_timeout(WAIT).map_err(|_| NetError::Aborted)?;
                ("image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg' width='1' height='1'/>")
            }
            "/lib/redirect.svg" | "/lib/hop.svg" => {
                let target = if path == "/lib/redirect.svg" { "https://cdn.test/lib/hop.svg" }
                    else { "https://site.test/lib/photo.svg" };
                let mut res = RawHttpResponse::new(302, "");
                res.headers = vec![("Location".into(), target.into()), ("Cache-Control".into(), "no-store".into())];
                return Ok(res);
            }
            "/lib/photo.svg" => ("image/svg+xml", "<svg xmlns='http://www.w3.org/2000/svg' width='2' height='2'/>"),
            _ => return Err(NetError::NoMockRoute),
        };
        let mut res = RawHttpResponse::new(200, body);
        res.headers = vec![("Content-Type".into(), kind.into()), ("Cache-Control".into(), "no-store".into())];
        Ok(res)
    }
}

struct Tab {
    page: PageSession,
    incoming: mpsc::Receiver<(BodyWriter, CancelToken)>,
    frame: Option<DisplayList>,
    wake: mpsc::Receiver<()>,
    hints: mpsc::Receiver<(String, ConnectionHint, CancelToken)>,
    interrupted: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
}

impl Tab {
    fn open() -> (Self, BodyWriter, CancelToken) {
        Self::encoded("text/html;charset=utf-8", None)
    }

    fn encoded(content_type: &'static str, coding: Option<&'static str>) -> (Self, BodyWriter, CancelToken) {
        Self::configured(content_type, coding, RuntimeConfig::default())
    }

    fn configured(content_type: &'static str, coding: Option<&'static str>, config: RuntimeConfig) -> (Self, BodyWriter, CancelToken) {
        let tab = Self::start("https://site.test/page", Vec::new(), Vec::new(), content_type, coding, config);
        let (body, cancel) = tab.incoming.recv_timeout(WAIT).unwrap();
        (tab, body, cancel)
    }

    /// Opens `url`, whose hops send the 103 fields `early` names for their paths and whose
    /// document answer carries `head` too. The document's body comes on `incoming`.
    fn hinted(url: &str, early: Vec<(&'static str, Fields)>, head: Fields) -> Self {
        Self::start(url, early, head, "text/html;charset=utf-8", None, RuntimeConfig::default())
    }

    fn start(url: &str, early: Vec<(&'static str, Fields)>, head: Fields, content_type: &'static str, coding: Option<&'static str>,
        config: RuntimeConfig) -> Self {
        let (html, incoming) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (notify, wake) = mpsc::channel();
        let requests = Arc::default();
        let (warm, hints) = mpsc::channel();
        let (stopped, interrupted) = mpsc::channel();
        let transport = Origin { html, coding, content_type, interrupted: stopped, hints: warm, gate: Mutex::new(gate), requests: Arc::clone(&requests),
            wake: notify.clone(), early, head };
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || { let _ = notify.send(()); })),
            download_sink: Some(Arc::new(|_, _| false)),
            ..config
        };
        let mut page = PageSession::with_transport(Size::new(400., 300.), config, transport);
        page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
        Self { page, incoming, frame: None, wake, hints, interrupted, release, requests }
    }

    fn paths(&self) -> Vec<String> {
        let mut paths: Vec<_> = self.requests.lock().unwrap().iter().map(|r| r.url.path().to_string()).collect();
        paths.sort();
        paths
    }

    fn until(&mut self, done: impl Fn(&Tab) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out with requests {:?}", self.paths());
            let _ = self.wake.recv_timeout(self.page.next_wakeup().unwrap_or(left).min(left));
            for event in self.page.poll(&mut FixedTextMeasurer) {
                if let RuntimeEvent::Page(PageEvent::Frame(list)) = event { self.frame = Some(list); }
            }
        }
    }

    fn eval(&mut self, source: &str) -> String {
        let cmd = PageCommand::EvalJs { id: 1, source: source.into() };
        self.page.handle_command(cmd, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{source}: {value}");
                Some(value)
            }
            _ => None,
        }).unwrap()
    }
}

#[test]
fn styled_content_reaches_the_display_list_while_the_html_peer_is_still_open() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(b"<link rel=stylesheet href=/lib/site.css><body><p>First</p>").unwrap();
    tab.until(|t| t.frame.as_ref().is_some_and(|list| list.text_runs().any(|r| r.text.contains("First"))));
    assert!(tab.page.is_loading());
    assert_eq!(tab.eval("document.readyState + ':' + getComputedStyle(document.querySelector('p')).color"), "loading:rgb(1, 2, 3)");
    let doc = &tab.page.devtools_network_entries()[0];
    assert!(doc.url.ends_with("/page"));
    assert_eq!((doc.state, doc.start_offset_ms), (makepad_web_runtime::DevToolsNetState::Pending, 0.));
    let id = doc.id;
    html.write(b"<p>Second</p>").unwrap();
    tab.until(|t| t.frame.as_ref().is_some_and(|list| list.text_runs().any(|r| r.text.contains("Second"))));
    assert!(tab.page.is_loading());
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/site.css"]);
    assert_eq!(tab.eval("document.querySelectorAll('p').length"), "2");
    let doc = &tab.page.devtools_network_entries()[0];
    assert_eq!((doc.id, doc.state, doc.start_offset_ms), (id, makepad_web_runtime::DevToolsNetState::Finished, 0.));
}

/// Hints for later pages never hold the load, and what a page asks for after it is its own work.
#[test]
fn a_page_has_loaded_whatever_it_prefetches_or_asks_for_later() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(b"<p>text</p><script nonce=test>
        var loads = 0;
        for (const href of ['/lib/retry.txt', '/lib/hang.js']) document.head.append(Object.assign(document.createElement('link'), { rel: 'prefetch', href }));
        onload = () => { loads++; document.body.append(Object.assign(new Image, { src: '/lib/hang.svg' })); };
        </script>").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading() && t.paths().len() == 3);
    assert_eq!(tab.eval("[loads, document.readyState].join()"), "1,complete");
    assert_eq!(tab.paths(), ["/lib/hang.js", "/lib/hang.svg", "/lib/retry.txt"]);
}

#[test]
fn scanner_fetches_behind_a_parser_block_before_eof_and_consumers_reuse_the_results() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(b"<!doctype html><base href=/lib/><title>First</title><script src=block.js></script>").unwrap();
    tab.until(|t| !t.paths().is_empty());
    assert_eq!(tab.paths(), ["/lib/block.js"]);
    assert_eq!(tab.eval("document.title + ':' + document.readyState"), "First:loading");
    html.write(br#"<meta name=referrer content=no-referrer>
        <link rel=stylesheet href=site.css>
        <link rel=preload as=script href=after.js crossorigin>
        <script src=after.js crossorigin></script>
        <script src=bad.js integrity="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="></script>
        <script src=https://blocked.test/no.js></script>
        <template><img src=never.svg></template>
        <body><img src=photo.svg><p id=t>"#).unwrap();
    html.write(b"caf\xc3").unwrap();
    let expected = ["/lib/after.js", "/lib/bad.js", "/lib/block.js", "/lib/photo.svg", "/lib/site.css"];
    tab.until(|t| t.paths().len() >= expected.len());
    assert_eq!(tab.paths(), expected);
    assert_eq!(tab.eval("typeof order"), "undefined");
    {
        let requests = tab.requests.lock().unwrap();
        for r in requests.iter().filter(|r| r.url.path() != "/lib/block.js") {
            assert!(!r.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("referer")), "{}", r.url);
            if r.url.path() == "/lib/after.js" {
                assert!(r.headers.iter().any(|(n, v)| n.eq_ignore_ascii_case("sec-fetch-mode") && v == "cors"));
            }
        }
    }
    tab.release.send(()).unwrap();
    tab.until(|t| t.page.stats().scripts_executed == 2);
    assert!(tab.page.is_loading());
    html.write(b"\xa9</p>").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), expected);
    assert_eq!(tab.eval("order + ':' + document.getElementById('t').textContent + ':' + document.readyState"), "AB:café:complete");
    assert_eq!(tab.page.stats().stylesheets_loaded, 1);
}

#[test]
fn outgoing_tasks_wait_for_an_uncommitted_navigation_and_resume_on_stop() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(b"<body>First").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("
        window.ran = [];
        requestAnimationFrame(() => ran.push('frame'));
        requestIdleCallback(() => ran.push('idle'));
        onmessage = () => ran.push('message');
        postMessage('queued', '*');
        setTimeout(() => ran.push('timer'), 0);
        ran.length
    "), "0");
    assert!(tab.page.has_pending_raf());
    assert_eq!(tab.page.next_wakeup(), Some(Duration::ZERO));
    tab.page.handle_command(PageCommand::Navigate { url: "https://site.test/held".into() }, &mut FixedTextMeasurer);
    let (_writer, cancel) = tab.incoming.recv_timeout(WAIT).unwrap();
    tab.page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(tab.eval("ran.length"), "0");
    assert!(!tab.page.has_pending_raf());
    assert_eq!(tab.page.next_wakeup(), None);
    tab.page.handle_command(PageCommand::Stop, &mut FixedTextMeasurer);
    assert!(cancel.is_cancelled());
    tab.release.send(()).unwrap();
    assert!(tab.page.has_pending_raf());
    assert_eq!(tab.page.next_wakeup(), Some(Duration::ZERO));
    tab.page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(tab.eval("ran.sort().join()"), "frame,idle,message,timer");
}

#[test]
fn a_module_hint_starts_the_import_behind_a_blocker_and_the_graph_takes_its_cors_response() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<base href=/lib/><script src=block.js></script>
        <link rel=modulepreload href=child.mjs>
        <link rel=modulepreload as=script crossorigin href=child.mjs>
        <link rel=modulepreload as=image href=not-script.mjs>
        <link rel=modulepreload href=https://blocked.test/no.mjs>
        <script nonce=test type=module>
            import { message } from './child.mjs';
            globalThis.result = order + message;
        </script>"#).unwrap();
    tab.until(|t| t.paths().len() >= 2);
    let expected = ["/lib/block.js", "/lib/child.mjs"];
    assert_eq!(tab.paths(), expected);
    assert_eq!(tab.eval("typeof result"), "undefined");
    {
        let requests = tab.requests.lock().unwrap();
        let child = requests.iter().find(|r| r.url.path() == "/lib/child.mjs").unwrap();
        assert!(child.headers.iter().any(|(n, v)| n.eq_ignore_ascii_case("sec-fetch-mode") && v == "cors"));
    }
    tab.release.send(()).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("result"), "AM");
    assert_eq!(tab.paths(), expected);
}

#[test]
fn repeated_blocking_scripts_execute_twice_from_one_uncached_scanner_response() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<base href=/lib/><script src=block.js></script>
        <script src=after.js integrity="sha256-4IxT9c7FInOfAQorIu6LeYX659D8q9bM77JwEY5WU3k="></script>
        <script src=after.js></script>"#).unwrap();
    tab.until(|t| t.paths().len() >= 2);
    html.finish(vec![]).unwrap();
    tab.release.send(()).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/after.js", "/lib/block.js"]);
    assert_eq!(tab.eval("order"), "ABB");
}

#[test]
fn failed_scanned_link_allows_its_error_handler_to_fetch_again() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<script nonce=test>
        document.addEventListener('error', e => {
            if (e.target.id === 'retry') fetch('/lib/retry.txt').then(r => r.text()).then(s => document.title = s);
        }, true);
        </script>
        <link id=retry rel=preload as=fetch href=/lib/retry.txt crossorigin>"#).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| t.page.title() == "retried" && !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/retry.txt", "/lib/retry.txt"]);
}

#[test]
fn a_later_chunk_reuses_the_executed_script_for_a_link_and_another_script() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<base href=/lib/><script nonce=test>
        var order = 'A', observed = '';
        for (const type of ['load', 'error']) document.addEventListener(type, e => {
            if (e.target.id === 'late') document.title = observed += e.type;
        }, true);
        </script><script src=after.js></script>"#).unwrap();
    tab.until(|t| t.page.stats().scripts_executed == 2);
    assert_eq!(tab.eval("order"), "AB");
    html.write(br#"<link id=late rel=preload as=script href=after.js integrity="sha256-4IxT9c7FInOfAQorIu6LeYX659D8q9bM77JwEY5WU3k=">
         <script src=after.js></script>"#).unwrap();
    html.finish(vec![]).unwrap();
    // Preload verification runs independently of the window load event.
    tab.until(|t| !t.page.is_loading() && t.page.title() == "load");
    assert_eq!(tab.eval("observed + ':' + order"), "load:ABB");
    assert_eq!(tab.paths(), ["/lib/after.js"]);
}

#[test]
fn link_observers_check_integrity_independently_on_one_preloaded_resource() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<base href=/lib/><script nonce=test>
        var loads = [];
        for (const type of ['load', 'error']) document.addEventListener(type, e => {
            if (e.target.tagName === 'LINK') {
                loads.push(e.target.id + ':' + e.type);
                if (loads.length === 2) document.title = 'both';
            }
        }, true);
        </script>
        <link id=bad rel=preload as=script href=after.js integrity="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=">
        <link id=good rel=preload as=script href=after.js integrity="sha256-4IxT9c7FInOfAQorIu6LeYX659D8q9bM77JwEY5WU3k=">
        <script src=block.js></script><script src=after.js></script>"#).unwrap();
    tab.until(|t| t.paths().len() >= 2);
    html.finish(vec![]).unwrap();
    tab.release.send(()).unwrap();
    tab.until(|t| !t.page.is_loading() && t.page.title() == "both");
    assert_eq!(tab.eval("loads.sort().join() + ':' + order"), "bad:error,good:load:AB");
    assert_eq!(tab.paths(), ["/lib/after.js", "/lib/block.js"]);
}

#[test]
fn a_sheet_from_an_earlier_chunk_still_blocks_the_next_inline_script() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(b"<link rel=stylesheet href=/lib/slow.css><title>First</title>").unwrap();
    tab.until(|t| !t.paths().is_empty() && t.page.title() == "First");
    html.write(b"<script nonce=test>var ran = true</script><img src=/lib/photo.svg>").unwrap();
    tab.until(|t| t.paths().len() >= 2);
    assert_eq!(tab.eval("typeof ran"), "undefined");
    tab.release.send(()).unwrap();
    tab.until(|t| t.page.stats().scripts_executed == 1);
    assert!(tab.page.is_loading());
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("ran"), "true");
    assert_eq!(tab.paths(), ["/lib/photo.svg", "/lib/slow.css"]);
    let requests = tab.page.devtools_network_entries();
    let sheet = requests.iter().find(|e| e.url.ends_with("/lib/slow.css")).unwrap();
    let image = requests.iter().find(|e| e.url.ends_with("/lib/photo.svg")).unwrap();
    assert!(image.start_offset_ms < sheet.start_offset_ms + sheet.duration_ms);
}

fn compressed_html(coding: &'static str) {
    let (mut tab, mut html, _) = Tab::encoded("text/html", Some(coding));
    let head = b"<meta charset=utf-8><title>Early</title><link rel=stylesheet href=/lib/site.css>";
    let (block, end) = match coding {
        "br" => {
            // One byte-aligned uncompressed Brotli meta-block.
            let prefix = (((head.len() - 1) as u32 | 1 << 16) << 4).to_le_bytes();
            ([&prefix[..3], head].concat(), vec![3])
        }
        "zstd" => {
            let prefix = ((head.len() as u32) << 3).to_le_bytes();
            ([b"\x28\xb5\x2f\xfd\0\0".as_slice(), &prefix[..3], head].concat(), vec![1, 0, 0])
        }
        "gzip" => (makepad_fast_inflate::gzip_compress(head, 1), makepad_fast_inflate::gzip_compress(b" ", 1)),
        _ => unreachable!(),
    };
    for part in block.chunks(7) { html.write(part).unwrap(); }
    tab.until(|t| t.page.title() == "Early" && !t.paths().is_empty());
    assert!(tab.page.is_loading());
    html.write(&end).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/site.css"]);
    let doc = tab.page.devtools_network_entries().iter().find(|e| e.url.ends_with("/page")).unwrap();
    assert!(doc.error.is_none(), "{:?}", doc.error);
    assert_eq!(doc.decoded_bytes, head.len() + usize::from(coding == "gzip"));
}

#[test]
fn brotli_discovers_assets_before_eof() { compressed_html("br"); }

#[test]
fn zstd_discovers_assets_before_eof() { compressed_html("zstd"); }

#[test]
fn gzip_discovers_assets_before_eof() { compressed_html("gzip"); }

#[test]
fn encoding_selection_survives_split_bom_and_a_legacy_meta() {
    let (mut tab, mut html, _) = Tab::encoded("text/html;charset=windows-1252", None);
    html.write(b"\xef").unwrap();
    html.write(b"\xbb\xbf<title>caf\xc3\xa9</title><link rel=stylesheet href=/lib/site.css>").unwrap();
    tab.until(|t| !t.paths().is_empty());
    assert_eq!(tab.eval("document.title + ':' + document.characterSet"), "café:UTF-8");
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    let (mut tab, mut html, _) = Tab::encoded("text/html", None);
    html.write(b"<meta charset=windows-").unwrap();
    html.write(b"1252><title>caf\xe9</title><link rel=stylesheet href=/lib/site.css>").unwrap();
    tab.until(|t| t.page.title() == "café" && !t.paths().is_empty());
    assert!(tab.page.is_loading());
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("document.title + ':' + document.characterSet"), "café:windows-1252");
    assert_eq!(tab.paths(), ["/lib/site.css"]);
}

#[test]
fn no_declared_encoding_still_discovers_ascii_markup_before_the_tail() {
    let (mut tab, mut html, _) = Tab::encoded("text/html", None);
    html.write(b"<script src=/lib/block.js></script><link rel=stylesheet href=/lib/site.css>").unwrap();
    tab.until(|t| t.paths().len() >= 2);
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/site.css"]);
    html.write(b"<meta charset=windows-1252><title>caf\xe9</title>").unwrap();
    tab.release.send(()).unwrap();
    tab.until(|t| t.page.title() == "café");
    assert_eq!(tab.eval("document.characterSet + ':' + order"), "windows-1252:A");
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/site.css"]);
}

#[test]
fn a_tentative_prefix_never_executes_scripts_in_a_replacement_document() {
    let (mut tab, mut html, _) = Tab::encoded("text/html", None);
    html.write(br#"<script nonce=test>var ran = true;</script><link rel=stylesheet href=/lib/site.css>"#).unwrap();
    tab.until(|t| !t.paths().is_empty());
    assert_eq!(tab.eval("typeof ran"), "undefined");
    html.write(b"<meta charset=iso-2022-kr>").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("document.characterSet + ':' + typeof ran"), "replacement:undefined");
    assert_eq!(tab.paths(), ["/lib/site.css"]);
}

#[test]
fn streaming_decoders_retain_an_incomplete_character_across_network_reads() {
    let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
    let prefix = "<title>ready</title><link rel=stylesheet href=/lib/site.css><body><p>";
    let mut wide = utf16(&format!("\u{feff}{prefix}🎵</p>"));
    let rest = wide.split_off(utf16(prefix).len() + 5);
    for (content_type, first, last, expected) in [
        ("text/html;charset=utf-8", wide, rest, "UTF-16LE:🎵"),
        ("text/html;charset=shift_jis", [prefix.as_bytes(), b"\x82"].concat(), b"\xa0</p>".to_vec(), "Shift_JIS:あ"),
    ] {
        let (mut tab, mut html, _) = Tab::encoded(content_type, None);
        html.write(&first).unwrap();
        tab.until(|t| t.page.title() == "ready" && !t.paths().is_empty());
        assert!(tab.page.is_loading());
        html.write(&last).unwrap();
        html.finish(vec![]).unwrap();
        tab.until(|t| !t.page.is_loading());
        assert_eq!(tab.eval("document.characterSet + ':' + document.querySelector('p').textContent"), expected);
        assert_eq!(tab.paths(), ["/lib/site.css"]);
    }
}

#[test]
fn ready_script_runs_before_the_next_stalled_request_in_a_one_slot_pool() {
    let config = RuntimeConfig { max_inflight_fetches: 1, fetch_workers: 1, ..Default::default() };
    let (mut tab, mut html, _) = Tab::configured("text/html;charset=utf-8", None, config);
    html.write(b"<base href=/lib/><script src=block.js></script><script src=hang.js></script>").unwrap();
    tab.until(|t| t.paths() == ["/lib/block.js"]);
    tab.release.send(()).unwrap();
    tab.until(|t| t.page.stats().scripts_executed == 1 && t.paths().len() == 2);
    assert_eq!(tab.eval("order"), "A");
    html.finish(vec![]).unwrap();
    tab.until(|t| t.page.devtools_network_entries().iter().any(|e| e.url.ends_with("/page") && e.decoded_bytes > 0));
    assert!(tab.page.is_loading());
    tab.eval("window.stop()");
    tab.interrupted.recv_timeout(WAIT).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("document.readyState"), "complete");
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/hang.js"]);
}

#[test]
fn a_later_style_and_script_can_run_while_earlier_images_are_stalled() {
    let config = RuntimeConfig { max_inflight_fetches: 3, fetch_workers: 2, ..Default::default() };
    let (mut tab, mut html, _) = Tab::configured("text/html;charset=utf-8", None, config);
    let images: String = (0..20).map(|i| format!("<img src=/lib/slow-image-{i}>")).collect();
    html.write(b"<script nonce=test>var order = ''</script>").unwrap();
    html.write(images.as_bytes()).unwrap();
    tab.until(|t| t.paths().len() >= 2);
    html.write(b"<link rel=stylesheet href=/lib/site.css><script src=/lib/after.js></script>").unwrap();
    tab.until(|t| t.page.stats().stylesheets_loaded == 1 && t.page.stats().scripts_executed == 2);
    assert_eq!(tab.eval("order"), "B");
    let paths = tab.paths();
    assert_eq!(paths.iter().filter(|s| s.contains("slow-image")).count(), 2);
    assert_eq!(paths.len(), 4);
    for _ in 0..20 { tab.release.send(()).unwrap(); }
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths().len(), 22);
}

#[test]
fn hints_warm_each_origin_once_ahead_of_parser_and_obey_connect_src() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<script src=/lib/block.js></script>
        <meta http-equiv=content-security-policy content="connect-src https://assets.test https://cdn.test">
        <link rel=preconnect href=https://assets.test/images>
        <link rel=preconnect href=//assets.test/scripts>
        <link rel=dns-prefetch href=//cdn.test>
        <link rel=dns-prefetch href=//cdn.test>
        <link rel=preconnect href=https://denied.test/>
        <link rel=dns-prefetch href=https://denied.test/>
        <link rel=preconnect href=http://assets.test/>
        <link rel=preconnect href=https://assets.test:22/>"#).unwrap();
    tab.until(|t| !t.paths().is_empty());
    let mut hints = Vec::new();
    for _ in 0..2 {
        let (origin, kind, cancel) = tab.hints.recv_timeout(WAIT).unwrap();
        assert!(!cancel.is_cancelled());
        hints.push((origin, kind));
    }
    hints.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(hints, [("https://assets.test".into(), ConnectionHint::Preconnect), ("https://cdn.test".into(), ConnectionHint::DnsPrefetch)]);
    tab.release.send(()).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/block.js"]);
    assert!(tab.hints.try_recv().is_err());
}

fn link(value: &str) -> Fields {
    vec![("Link".into(), value.into())]
}

fn warmed(tab: &Tab, count: usize) -> Vec<(String, ConnectionHint)> {
    let mut hints: Vec<_> = (0..count).map(|_| {
        let (origin, kind, cancel) = tab.hints.recv_timeout(WAIT).unwrap();
        assert!(!cancel.is_cancelled());
        (origin, kind)
    }).collect();
    hints.sort_by(|a, b| a.0.cmp(&b.0));
    hints
}

#[test]
fn early_hints_preload_what_the_document_takes_once_and_warm_only_https_origins() {
    let early = link("</lib/site.css>; rel=preload; as=style, </lib/after.js>; rel=preload; as=fetch, \
        <https://assets.test/images>; rel=preconnect, <http://plain.test/>; rel=preconnect");
    let mut tab = Tab::hinted("https://site.test/page", vec![("/page", early)], Vec::new());
    tab.until(|t| t.paths() == ["/lib/site.css"]);
    assert_eq!(warmed(&tab, 1), [("https://assets.test".into(), ConnectionHint::Preconnect)]);
    let (mut html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
    html.write(b"<link rel=stylesheet href=/lib/site.css><body><p>styled").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/site.css"], "the document took the early preload");
    assert_eq!(tab.eval("getComputedStyle(document.querySelector('p')).color"), "rgb(1, 2, 3)");
    assert!(tab.hints.try_recv().is_err());
}

#[test]
fn early_hints_of_a_redirected_hop_are_dropped_and_their_preloads_interrupted() {
    let early = vec![("/moved", link("</lib/hang.svg>; rel=preload; as=image")), ("/page", link("</lib/site.css>; rel=preload; as=style"))];
    let mut tab = Tab::hinted("https://site.test/moved", early, Vec::new());
    tab.until(|t| t.paths() == ["/lib/hang.svg"]);
    tab.release.send(()).unwrap();
    let (mut html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
    html.write(b"<link rel=stylesheet href=/lib/site.css><body><img src=/lib/photo.svg>").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    tab.interrupted.recv_timeout(WAIT).unwrap();
    assert_eq!(tab.paths(), ["/lib/hang.svg", "/lib/photo.svg", "/lib/site.css"]);
    assert_eq!(tab.page.stats().images_loaded, 1);
}

#[test]
fn early_hints_obey_their_own_policy_and_plain_http_navigations_take_none() {
    let early = || {
        let mut fields = link("</lib/site.css>; rel=preload; as=style, </lib/photo.svg>; rel=preload; as=image, \
            <https://assets.test>; rel=preconnect");
        fields.push(("Content-Security-Policy".into(), "style-src 'none'; connect-src 'none'".into()));
        fields
    };
    for (url, taken) in [("https://site.test/page", &["/lib/after.js", "/lib/photo.svg"][..]), ("http://site.test/page", &["/lib/after.js"])] {
        let mut tab = Tab::hinted(url, vec![("/page", early())], Vec::new());
        let (mut html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
        tab.until(|t| t.paths().len() == taken.len() - 1);
        html.write(b"<script src=/lib/after.js></script>").unwrap();
        html.finish(vec![]).unwrap();
        tab.until(|t| !t.page.is_loading());
        assert_eq!(tab.paths(), taken, "{url}");
        assert!(tab.hints.try_recv().is_err(), "{url}");
    }
}

#[test]
fn the_document_link_field_preloads_and_warms_as_its_elements_would() {
    let head = link("</lib/site.css>; rel=preload; as=style, <https://assets.test/x>; rel=preconnect, <//cdn.test>; rel=dns-prefetch");
    let mut tab = Tab::hinted("https://site.test/page", Vec::new(), head);
    let (mut html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
    // The document commits with its first bytes; they name nothing to fetch.
    html.write(b"<!doctype html><title>t</title>").unwrap();
    tab.until(|t| t.paths() == ["/lib/site.css"]);
    assert_eq!(warmed(&tab, 2), [("https://assets.test".into(), ConnectionHint::Preconnect), ("https://cdn.test".into(), ConnectionHint::DnsPrefetch)]);
    html.write(b"<link rel=stylesheet href=/lib/site.css><body><p>styled").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/site.css"]);
    assert_eq!(tab.eval("getComputedStyle(document.querySelector('p')).color"), "rgb(1, 2, 3)");
    assert!(tab.hints.try_recv().is_err());
}

#[test]
fn hints_and_documents_warm_at_most_six_origins_each() {
    let origins = |prefix: &str| (1..=8).map(|i| format!("<https://{prefix}{i}.test>; rel=preconnect")).collect::<Vec<_>>().join(", ");
    let mut tab = Tab::hinted("https://site.test/page", vec![("/page", link(&origins("early")))], Vec::new());
    let (mut html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
    let elements: String = (1..=8).map(|i| format!("<link rel=preconnect href=https://element{i}.test>")).collect();
    html.write(elements.as_bytes()).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    let hints = warmed(&tab, 12);
    assert_eq!(hints.iter().filter(|(origin, _)| origin.starts_with("https://early")).count(), 6);
    assert_eq!(hints.iter().filter(|(origin, _)| origin.starts_with("https://element")).count(), 6);
    assert!(tab.hints.recv_timeout(Duration::from_millis(50)).is_err());
}

#[test]
fn a_revisit_preconnects_to_the_origins_its_last_load_depended_on() {
    let mut tab = Tab::hinted("https://site.test/page", Vec::new(), Vec::new());
    let (mut html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
    html.write(b"<link rel=stylesheet href=https://static.site.test/lib/site.css><img src=https://images.test/lib/photo.svg>").unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/photo.svg", "/lib/site.css"]);
    assert!(tab.hints.try_recv().is_err());
    tab.page.handle_command(PageCommand::Navigate { url: "https://site.test/page".into() }, &mut FixedTextMeasurer);
    let (html, _) = tab.incoming.recv_timeout(WAIT).unwrap();
    // A picture of one visit counts for less than a sheet of the same site.
    assert_eq!(warmed(&tab, 1), [("https://static.site.test".into(), ConnectionHint::Preconnect)]);
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert!(tab.hints.try_recv().is_err());
}

#[test]
fn scanner_and_consumers_agree_on_referrers_failures_and_style_integrity() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<base href=/lib/>
        <link rel=stylesheet href=site.css referrerpolicy=no-referrer
            integrity="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=">
        <script src=block.js referrerpolicy=no-referrer></script>
        <script src=missing.js referrerpolicy=origin></script>
        <script src=after.js referrerpolicy=no-referrer></script>
        <img src=photo.svg referrerpolicy=no-referrer>"#).unwrap();
    tab.until(|t| t.paths().len() >= 5);
    tab.release.send(()).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/after.js", "/lib/block.js", "/lib/missing.js", "/lib/photo.svg", "/lib/site.css"]);
    for r in tab.requests.lock().unwrap().iter() {
        let sent = r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("referer")).map(|(_, v)| v.as_str());
        assert_eq!(sent, (r.url.path() == "/lib/missing.js").then_some("https://site.test/"), "{}", r.url);
    }
    assert_eq!(tab.page.stats().stylesheets_loaded, 0);
    assert_eq!(tab.eval("order"), "AB");
}

#[test]
fn a_partial_document_never_commits_twice_after_a_body_error() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(b"<title>Kept</title><link rel=stylesheet href=/lib/site.css><body>partial").unwrap();
    tab.until(|t| !t.paths().is_empty());
    assert_eq!(tab.eval("history.length + ':' + document.readyState"), "1:loading");
    drop(html);
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.eval("history.length + ':' + document.title + ':' + document.readyState"), "1:Kept:complete");
}

#[test]
fn stop_interrupts_an_unfinished_navigation_and_inflight_speculation() {
    let (mut tab, mut html, cancel) = Tab::open();
    html.write(b"<!doctype html><link rel=stylesheet href=/lib/site.css><script src=/lib/hang.js></script>").unwrap();
    tab.until(|t| t.paths().len() >= 2);
    tab.page.handle_command(PageCommand::Stop, &mut FixedTextMeasurer);
    assert!(cancel.is_cancelled());
    assert!(matches!(html.write(b"<img src=/too-late>"), Err(NetError::Aborted)));
    assert!(!tab.page.is_loading());
    let log = tab.page.devtools_network_entries();
    assert_eq!(log[0].state, makepad_web_runtime::DevToolsNetState::Failed);
    assert!(!log.iter().any(|e| e.state == makepad_web_runtime::DevToolsNetState::Pending));
    tab.interrupted.recv_timeout(WAIT).unwrap();
    assert_eq!(tab.paths(), ["/lib/hang.js", "/lib/site.css"]);
}

#[test]
fn replacing_a_page_interrupts_the_picture_holding_the_only_network_slot() {
    let config = RuntimeConfig { max_inflight_fetches: 1, fetch_workers: 1, ..Default::default() };
    let (mut tab, mut html, cancel) = Tab::configured("text/html;charset=utf-8", None, config);
    // A picture defers candidate selection to the DOM and has no scanner job.
    html.write(b"<body><picture><img src=/lib/hang.svg></picture>").unwrap();
    tab.until(|t| !t.paths().is_empty());
    assert_eq!(tab.paths(), ["/lib/hang.svg"]);
    let next = PageCommand::LoadHtml {
        base_url: "https://site.test/next".into(),
        html: "<link rel=stylesheet href=/lib/site.css><body><p>next</p>".into(),
    };
    tab.page.handle_command(next, &mut FixedTextMeasurer);
    assert!(cancel.is_cancelled());
    tab.interrupted.recv_timeout(WAIT).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/hang.svg", "/lib/site.css"]);
    assert_eq!(tab.page.stats().stylesheets_loaded, 1);
    assert_eq!(tab.eval("document.querySelector('p').textContent"), "next");
}

#[test]
fn window_stop_and_document_open_detach_the_network_parser() {
    for replace in [false, true] {
        let (mut tab, mut html, cancel) = Tab::open();
        html.write(b"<title>partial</title><body>prefix<script src=/lib/hang.js></script>").unwrap();
        tab.until(|t| t.paths() == ["/lib/hang.js"]);
        if replace {
            tab.eval("document.open(); document.write('<title>replacement</title><body>new'); document.close();");
        } else {
            tab.eval("window.stop()");
        }
        tab.until(|t| !t.page.is_loading());
        assert!(cancel.is_cancelled());
        tab.interrupted.recv_timeout(WAIT).unwrap();
        assert!(html.write(b"<p>late</p>").is_err());
        assert_eq!(tab.eval("document.title"), if replace { "replacement" } else { "partial" });
        assert_eq!(tab.eval("document.readyState"), "complete");
    }
}

#[test]
fn replacing_a_page_leaves_the_attachment_with_its_download_owner() {
    struct Attachment(mpsc::Sender<BodyWriter>);
    impl NetTransport for Attachment {
        fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            Err(NetError::NoMockRoute)
        }

        fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
            let (writer, body) = IncomingBody::pipe(req.window, cancel)?;
            self.0.send(writer).unwrap();
            let headers = vec![("Content-Type".into(), "text/html".into()),
                ("Content-Disposition".into(), "attachment; filename=save.html".into())];
            Ok(StreamResponse { head: StreamHead { status: 200, status_text: None, headers, peer_ip: None }, body })
        }
    }

    let (writer, incoming) = mpsc::channel();
    let (sink, downloads) = mpsc::channel();
    let config = RuntimeConfig {
        download_sink: Some(Arc::new(move |event, control| sink.send((event, control.clone())).is_ok())),
        ..Default::default()
    };
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, Attachment(writer));
    page.handle_command(PageCommand::Navigate { url: "https://site.test/file".into() }, &mut FixedTextMeasurer);
    let mut html = incoming.recv_timeout(WAIT).unwrap();
    let (started, control) = downloads.recv_timeout(WAIT).unwrap();
    assert!(matches!(started, RuntimeEvent::DownloadStarted { filename, .. } if filename == "save.html"));
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    assert!(!page.is_loading());
    page.handle_command(PageCommand::LoadHtml { base_url: "https://next.test/".into(),
        html: "<title>Next</title>".into() }, &mut FixedTextMeasurer);
    assert_eq!(page.title(), "Next");
    assert!(!control.is_canceled());
    html.write(b"<title>Saved</title>").unwrap();
    html.finish(vec![]).unwrap();
    let (event, _) = downloads.recv_timeout(WAIT).unwrap();
    assert!(matches!(event, RuntimeEvent::DownloadChunk { id, bytes } if id == control.id() && bytes == b"<title>Saved</title>"));
    let (event, _) = downloads.recv_timeout(WAIT).unwrap();
    assert!(matches!(event, RuntimeEvent::DownloadFinished { id } if id == control.id()));
    assert_eq!(page.title(), "Next");
}

#[test]
fn the_next_chunk_observes_script_changes_to_base_referrer_and_csp() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<!doctype html><meta name=referrer content=origin>
        <script nonce=test>
          var order = "A";
          var base = document.createElement('base');
          base.setAttribute('href', '/lib/');
          document.head.appendChild(base);
          var policy = document.createElement('meta');
          policy.setAttribute('http-equiv', 'Content-Security-Policy');
          policy.setAttribute('content', "img-src 'none'");
          document.head.appendChild(policy);
        </script>"#).unwrap();
    tab.until(|t| t.page.stats().scripts_executed == 1);
    html.write(br#"<meta name=referrer content=never><script src=after.js></script>
        <body><img src=photo.svg>"#).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/after.js"]);
    assert!(!tab.requests.lock().unwrap()[0].headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer")));
    assert_eq!(tab.eval("order"), "AB");
}

#[test]
fn the_next_chunk_observes_script_changes_even_if_the_parser_is_blocked() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<script nonce=test>
        const base = document.createElement('base');
        base.setAttribute('href', '/lib/');
        document.head.appendChild(base);
        const policy = document.createElement('meta');
        policy.setAttribute('name', 'referrer');
        policy.setAttribute('content', 'no-referrer');
        document.head.appendChild(policy);
        </script><script src=/lib/block.js referrerpolicy=no-referrer></script>"#).unwrap();
    tab.until(|t| t.page.stats().scripts_executed == 1 && t.paths() == ["/lib/block.js"]);
    html.write(b"<script src=after.js></script>").unwrap();
    tab.until(|t| t.paths().len() >= 2);
    assert_eq!(tab.paths(), ["/lib/after.js", "/lib/block.js"]);
    html.finish(vec![]).unwrap();
    tab.release.send(()).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/after.js", "/lib/block.js"]);
    for req in tab.requests.lock().unwrap().iter() {
        assert!(!req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("referer")), "{}", req.url);
    }
    assert_eq!(tab.eval("order"), "AB");
}

#[test]
fn image_link_checks_its_own_integrity_and_a_dangling_image_never_loads() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<script nonce=test>
         var observed = '';
         for (const type of ['load', 'error']) document.addEventListener(type, e => {
             if (e.target.id) observed += e.target.id + ':' + e.type + ';';
             if (e.target.id === 'hint') document.title = 'verified';
         }, true);
         </script><link id=hint rel=preload as=image href=/lib/photo.svg integrity="sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=">
         <body><img id=real src=/lib/photo.svg><img src="/uncertain
         <markup">"#).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading() && t.page.title() == "verified");
    assert_eq!(tab.eval("observed.split(';').filter(Boolean).sort().join()"), "hint:error,real:load");
    assert_eq!(tab.paths(), ["/lib/photo.svg"]);
}

#[test]
fn scanner_checks_each_redirect_before_sending_to_the_next_host() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<meta http-equiv=content-security-policy content="img-src 'self'">
        <script src=/lib/block.js></script><img src=/lib/redirect.svg>"#).unwrap();
    tab.until(|t| t.paths().len() >= 2);
    html.finish(vec![]).unwrap();
    tab.release.send(()).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/redirect.svg"]);
    assert_eq!(tab.page.stats().images_loaded, 0);
}

#[test]
fn consumers_check_the_redirect_chain_again_when_policy_tightens_after_a_preload() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<script src=/lib/block.js></script><link rel=preload as=image href=/lib/redirect.svg>"#).unwrap();
    tab.until(|t| t.paths().len() >= 4);
    html.write(br#"<meta http-equiv=content-security-policy content="img-src 'self'">
        <body><img src=/lib/redirect.svg>"#).unwrap();
    html.finish(vec![]).unwrap();
    tab.release.send(()).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/hop.svg", "/lib/photo.svg", "/lib/redirect.svg"]);
    assert_eq!(tab.page.stats().images_loaded, 0, "the middle redirect was refused");
}

#[test]
fn meta_csp_and_base_are_applied_in_source_order_to_the_scanner() {
    let (mut tab, mut html, _) = Tab::open();
    html.write(br#"<!doctype html><base href=/lib/>
        <script src=block.js></script>
        <meta http-equiv=content-security-policy content="img-src 'none'; script-src 'none'">
        <script src=after.js></script><link rel=stylesheet href=site.css>
        <body><img src=photo.svg>"#).unwrap();
    tab.until(|t| t.paths().len() >= 2);
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/site.css"]);
    tab.release.send(()).unwrap();
    html.finish(vec![]).unwrap();
    tab.until(|t| !t.page.is_loading());
    assert_eq!(tab.paths(), ["/lib/block.js", "/lib/site.css"]);
    assert_eq!(tab.eval("order"), "A");
}

#[test]
fn streamed_document_cache_requires_valid_eof_and_revalidates_on_reload() {
    struct Compressed(Arc<Mutex<Vec<makepad_web_net::Headers>>>);
    impl NetTransport for Compressed {
        fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
            Err(NetError::NoMockRoute)
        }

        fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
            let (mut writer, body) = IncomingBody::pipe(req.window, cancel)?;
            let conditional = req.headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("if-none-match") && v == "\"valid\"");
            let mut requests = self.0.lock().unwrap();
            requests.push(req.headers);
            let mut headers = vec![("ETag".into(), "\"valid\"".into()),
                ("Cache-Control".into(), if req.url.path() == "/private" { "no-store" } else { "max-age=600" }.into())];
            let status = if conditional { 304 } else {
                let broken = requests.len() == 1;
                let title = if broken { "truncated" } else { "complete" };
                let bytes = makepad_fast_inflate::gzip_compress(format!("<title>{title}</title>").as_bytes(), 1);
                headers.push(("Content-Type".into(), "text/html;charset=utf-8".into()));
                headers.push(("Content-Encoding".into(), "gzip".into()));
                headers.push(("Content-Length".into(), (bytes.len() + usize::from(broken)).to_string().into()));
                writer.write(&bytes)?;
                200
            };
            writer.finish(vec![])?;
            Ok(StreamResponse { head: StreamHead { status, status_text: None, headers, peer_ip: None }, body })
        }
    }

    let requests = Arc::default();
    let config = RuntimeConfig { download_sink: Some(Arc::new(|_, _| false)), ..Default::default() };
    let mut page = PageSession::with_transport(Size::new(400., 300.), config, Compressed(Arc::clone(&requests)));
    let mut load = |cmd, count| {
        page.handle_command(cmd, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        assert!(!page.is_loading());
        assert_eq!(requests.lock().unwrap().len(), count);
        if count > 1 { assert_eq!(page.title(), "complete"); }
    };
    let navigate = || PageCommand::Navigate { url: "https://site.test/page".into() };
    load(navigate(), 1);
    load(navigate(), 2);
    load(navigate(), 2);
    load(PageCommand::Reload, 3);
    load(navigate(), 3);
    for count in 4..=5 {
        load(PageCommand::Navigate { url: "https://site.test/private".into() }, count);
    }
    assert!(requests.lock().unwrap()[2].iter().any(|(k, v)| k.eq_ignore_ascii_case("if-none-match") && v == "\"valid\""));
}
