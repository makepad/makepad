#![forbid(unsafe_code)]
//! `html/browsers/` behaviour: frame fragments, error pages, inherited origins and popups.

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A mock whose recorded requests the test keeps reading.
struct Recorded(Arc<MockTransport>);

impl NetTransport for Recorded {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(req, limits)
    }
}

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn route(mock: &mut MockTransport, address: &str, body: &str) {
    let mut res = RawHttpResponse::new(200, body.as_bytes());
    res.headers.push(("Content-Type".into(), "text/html".into()));
    mock.insert("GET", &Url::parse(address).unwrap(), res);
}

fn open(mock: MockTransport) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    let value = page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "eval threw {value} in {source}");
            Some(value)
        }
        _ => None,
    });
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    value.expect("eval result")
}

/// Frame documents load after the page's own load, so wait for what `source` should say.
fn wait_for(page: &mut PageSession, source: &str, expected: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let value = eval(page, source);
        if value == expected { return; }
        assert!(Instant::now() < deadline, "{source}: {value:?}, expected {expected:?}");
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
}

fn page_with(body: &str, routes: &[(&str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, body);
    for (path, body) in routes {
        route(&mut mock, path, body);
    }
    open(mock)
}

#[test]
fn a_frame_document_scrolls_to_its_fragment() {
    let child = "<body style='margin:0;height:5000px'><p id=t style='position:absolute;top:2000px;margin:0'>t</p>\
        <script>onload=()=>parent.seen=scrollY</script>";
    let mut page = page_with("<iframe id=f src='/child#t'></iframe>", &[("https://home.test/child", child)]);
    wait_for(&mut page, "String(window.seen)", "2000");
}

#[test]
fn an_svg_document_in_a_frame_does_not_scroll_to_its_fragment() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<iframe id=f src='/tall.svg#far'></iframe>");
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='300' height='3000'><rect id='far' y='2500' width='300' height='50'/></svg>";
    let mut res = RawHttpResponse::new(200, svg.as_bytes());
    res.headers.push(("Content-Type".into(), "image/svg+xml".into()));
    mock.insert("GET", &Url::parse("https://home.test/tall.svg").unwrap(), res);
    let mut page = open(mock);
    wait_for(&mut page, "var d=document.getElementById('f').contentDocument; String(!!d&&d.querySelectorAll(':target').length)", "1");
    assert_eq!(eval(&mut page, "var w=document.getElementById('f').contentWindow; var at=w.scrollY; w.scrollTo(0,2500); [at,w.scrollY>2000].join()"),
        "0,true");
}

#[test]
fn a_frame_that_fails_to_load_shows_no_document_of_the_parent_origin() {
    let mut page = page_with("<script>var loads=0</script><iframe id=f src='/missing' onload='loads++'></iframe>", &[]);
    wait_for(&mut page, "[loads, document.getElementById('f').contentDocument].join()", "1,");
}

#[test]
fn about_blank_takes_the_origin_of_the_document_that_navigated_there() {
    let child = "<script>onmessage=()=>{parent.frames[1].location='about:blank'}</script>";
    let mut page = page_with("<iframe src='https://other.test/child'></iframe><iframe id=b></iframe>",
        &[("https://other.test/child", child)]);
    wait_for(&mut page, "String(document.getElementById('b').contentDocument!==null)", "true");
    eval(&mut page, "frames[0].postMessage('go','*')");
    wait_for(&mut page, "String(document.getElementById('b').contentDocument)", "null");
}

#[test]
fn renaming_a_frame_element_keeps_its_window_name() {
    let mut page = page_with("<iframe id=f name=first></iframe>", &[]);
    wait_for(&mut page, "var f=document.getElementById('f'), w=f.contentWindow; f.setAttribute('name','other'); w.name", "first");
}

#[test]
fn popup_is_decided_by_noopener_and_split() {
    let mut page = page_with("", &[]);
    page.set_hosted_popups(true);
    assert_eq!(eval(&mut page, "['popup','split','split,popup','split=0'].map(f=>window.open('','_blank',f).menubar.visible).join()"),
        "false,true,false,false");
}

#[test]
fn repeated_content_type_fields_type_a_frame_document_together() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<iframe id=f src='/child'></iframe>");
    let mut res = RawHttpResponse::new(200, b"<b>hi</b>");
    res.headers = vec![("Content-Type".into(), "text/html".into()), ("Content-Type".into(), "text/plain".into())];
    mock.insert("GET", &Url::parse("https://home.test/child").unwrap(), res);
    let mut page = open(mock);
    wait_for(&mut page, "var d=document.getElementById('f').contentDocument; d.contentType+' '+d.body.textContent", "text/plain <b>hi</b>");
}

#[test]
fn a_keepalive_fetch_in_unload_outlives_its_window() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "");
    route(&mut mock, "https://home.test/child", "<script>onunload=()=>{fetch('/ping',{keepalive:true})}</script>");
    route(&mut mock, "https://home.test/ping", "");
    let mock = Recorded(Arc::new(mock));
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Recorded(mock.0.clone()));
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page.set_hosted_popups(true);
    eval(&mut page, "var w=window.open('/child')");
    wait_for(&mut page, "w.location.pathname+w.document.readyState", "/childcomplete");
    eval(&mut page, "w.close()");
    let deadline = Instant::now() + WAIT;
    while !mock.0.requests().iter().any(|r| r.url.path() == "/ping") {
        assert!(Instant::now() < deadline, "the keepalive request was never sent");
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
}

#[test]
fn a_frame_hash_assignment_scrolls_before_the_setter_returns() {
    let child = "<body style='margin:0;height:5000px'><p id=t style='position:absolute;top:1500px;margin:0'>t</p>";
    let mut page = page_with("<iframe id=f src='/child'></iframe>", &[("https://home.test/child", child)]);
    wait_for(&mut page, "String(document.getElementById('f').contentDocument.getElementById('t')!==null)", "true");
    assert_eq!(eval(&mut page, "var w=document.getElementById('f').contentWindow; w.location.hash='t'; String(w.scrollY)"), "1500");
}

#[test]
fn a_removed_frame_hears_unload_and_its_keepalive_fetch_goes_out() {
    let child = "<script>for (const type of ['pagehide', 'unload']) addEventListener(type, () => {\
        fetch('https://other.test/' + type, {keepalive: true, mode: 'no-cors'});\
        parent.postMessage(type, '*') })</script>";
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<script>var heard=[]; onmessage=e=>heard.push(e.data)</script>\
        <iframe id=f src='https://other.test/child'></iframe>");
    for address in ["https://other.test/child", "https://other.test/pagehide", "https://other.test/unload"] {
        route(&mut mock, address, if address.ends_with("child") { child } else { "" });
    }
    let mock = Arc::new(mock);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Recorded(mock.clone()));
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    wait_for(&mut page, "String(document.getElementById('f').contentWindow !== null)", "true");
    eval(&mut page, "document.getElementById('f').remove()");
    wait_for(&mut page, "heard.join()", "pagehide,unload");
    let deadline = Instant::now() + WAIT;
    while !["pagehide", "unload"].iter().all(|kind| mock.requests().iter().any(|r| r.url.path() == format!("/{kind}"))) {
        assert!(Instant::now() < deadline, "the keepalive requests never left");
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
}

#[test]
fn closing_a_window_unloads_the_frames_inside_it() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<script>var heard=[]</script>");
    route(&mut mock, "https://home.test/child", "<script>onload=()=>{\
        const f = document.body.appendChild(document.createElement('iframe'));\
        f.contentWindow.addEventListener('unload', () => {\
            opener.heard.push('unload');\
            f.contentWindow.fetch('/ping', {keepalive: true});\
        });\
        opener.heard.push('ready') }</script><body>");
    route(&mut mock, "https://home.test/ping", "");
    let mock = Arc::new(mock);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Recorded(mock.clone()));
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    page.set_hosted_popups(true);
    eval(&mut page, "var w=window.open('/child')");
    wait_for(&mut page, "heard.join()", "ready");
    eval(&mut page, "w.close()");
    wait_for(&mut page, "heard.join()", "ready,unload");
    let deadline = Instant::now() + WAIT;
    while !mock.requests().iter().any(|r| r.url.path() == "/ping") {
        assert!(Instant::now() < deadline, "the keepalive request was never sent");
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
}

#[test]
fn a_frame_response_headers_fetch_its_links_and_refresh_it() {
    let mut mock = MockTransport::default();
    route(&mut mock, HOME, "<iframe id=f src='/child'></iframe>");
    let mut child = RawHttpResponse::new(200, b"<body>first".as_slice());
    child.headers = [("Content-Type", "text/html"), ("Link", "</icon>; rel=icon, </next>; rel=next"),
        ("Refresh", "0; url=/second")].map(|(k, v)| (k.to_string(), v.to_string())).to_vec();
    mock.insert("GET", &Url::parse("https://home.test/child").unwrap(), child);
    route(&mut mock, "https://home.test/second", "<body>second");
    route(&mut mock, "https://home.test/icon", "");
    let mock = Arc::new(mock);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), Recorded(mock.clone()));
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    wait_for(&mut page, "document.getElementById('f').contentDocument.body.textContent", "second");
    let asked = |path: &str| mock.requests().iter().any(|r| r.url.path() == path);
    assert!(asked("/icon") && !asked("/next"));
}
