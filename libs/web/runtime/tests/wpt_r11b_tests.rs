#![forbid(unsafe_code)]
//! XHR bodies and addresses, `Origin.from`, history state and `javascript:` links.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

/// Answers every address with the same windows-1252 page and records what was asked.
struct Server(Arc<Mutex<Vec<RawHttpRequest>>>);

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.lock().unwrap().push(req.clone());
        let mut res = RawHttpResponse::new(200, &b"<!doctype html><body></body>"[..]);
        res.headers.push(("Content-Type".into(), "text/html;charset=windows-1252".into()));
        Ok(res)
    }
}

struct Tab {
    page: PageSession,
    requests: Arc<Mutex<Vec<RawHttpRequest>>>,
}

impl Tab {
    fn new() -> Self {
        let requests = Arc::default();
        let mut page = PageSession::with_transport(Size::new(400., 200.), RuntimeConfig::default(), Server(Arc::clone(&requests)));
        page.handle_command(PageCommand::Navigate { url: "https://page.test/".into() }, &mut FixedTextMeasurer);
        page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        Self { page, requests }
    }

    fn eval(&mut self, source: &str) -> String {
        let command = PageCommand::EvalJs { id: 1, source: source.into() };
        let value = self.page.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{value} while evaluating {source}");
                Some(value)
            }
            _ => None,
        });
        self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        value.expect("eval result")
    }

    fn wait_for(&mut self, source: &str, expected: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let value = self.eval(source);
            if value == expected { return; }
            assert!(Instant::now() < deadline, "{source}: {value:?}, expected {expected:?}");
            self.page.poll(&mut FixedTextMeasurer);
            std::thread::yield_now();
        }
    }

    fn sent(&self) -> Vec<RawHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[test]
fn xhr_writes_xml_bodies_as_xml_and_queries_in_the_document_charset() {
    let mut t = Tab::new();
    t.eval("const x = new XMLHttpRequest(); x.open('POST', '/a?\\u00df', false);\
        x.send(new DOMParser().parseFromString('<a><b></b><h:p xmlns:h=\"http://www.w3.org/1999/xhtml\"/>\
        <h:br xmlns:h=\"http://www.w3.org/1999/xhtml\"/></a>', 'application/xml')); 0");
    let request = t.sent().pop().unwrap();
    assert_eq!(request.url.query(), Some("%DF"));
    let body = String::from_utf8(request.body).unwrap();
    assert!(body.contains("<b/>") && body.contains("></p>") && body.contains(" />"), "{body}");
}

#[test]
fn location_queries_use_the_document_charset() {
    let mut t = Tab::new();
    t.eval("location.href = '/next?\\u00df'; 0");
    assert_eq!(t.sent().last().unwrap().url.query(), Some("%DF"));
}

#[test]
fn an_svg_link_has_an_animated_href_and_an_origin() {
    let mut t = Tab::new();
    let value = t.eval("const svg = 'http://www.w3.org/2000/svg';\
        const a = document.createElementNS(svg, 'a'), b = document.createElementNS(svg, 'a');\
        a.href.baseVal = 'https://one.test/x';\
        b.setAttributeNS('http://www.w3.org/1999/xlink', 'xlink:href', 'data:text/plain,x');\
        [a.getAttribute('href'), a.href.animVal, Origin.from(a).opaque, Origin.from(b).opaque, b.href.baseVal].join(' ')");
    assert_eq!(value, "https://one.test/x https://one.test/x false true data:text/plain,x");
}

#[test]
fn history_state_must_be_cloneable() {
    let mut t = Tab::new();
    let value = t.eval("let name = 'none';\
        try { history.pushState({f() {}}, '') } catch (e) { name = e.name }\
        history.pushState({n: 1}, ''); name + ' ' + history.state.n");
    assert_eq!(value, "DataCloneError 1");
}

#[test]
fn a_javascript_link_aimed_at_a_frame_replaces_that_document() {
    let mut t = Tab::new();
    t.eval("const f = document.createElement('iframe'); f.name = 'out';\
        const a = document.createElement('a'); a.target = 'out'; a.href = \"javascript:'made'\";\
        document.body.append(f, a); a.click(); 0");
    t.wait_for("document.querySelector('iframe').contentDocument.body.textContent", "made");
}
