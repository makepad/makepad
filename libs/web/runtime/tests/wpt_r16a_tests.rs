#![forbid(unsafe_code)]
//! A turn's action queue, `<object>`/`<embed>` navigations and fallback, the sheets shadow trees
//! load, and `@namespace` selectors.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

/// Every request's path and `Sec-Fetch-Dest`.
#[derive(Clone, Default)]
struct Server(Arc<Mutex<Vec<(String, String)>>>);

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let path = req.url.to_string().rsplit('/').next().unwrap_or("").to_string();
        let dest = req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("sec-fetch-dest")).map_or("", |(_, v)| v);
        self.0.lock().unwrap().push((path.clone(), dest.to_string()));
        let (status, kind, body) = match path.as_str() {
            "missing.html" => (404, "text/html", "<p>not here"),
            "box.css" => (200, "text/css", ".linked { width: 31px }"),
            "more.css" => (200, "text/css", ".imported { width: 32px }"),
            _ => (200, "text/html", "<!doctype html><body></body>"),
        };
        let mut res = RawHttpResponse::new(status, body.as_bytes());
        res.headers.push(("Content-Type".into(), kind.into()));
        Ok(res)
    }
}

fn page(server: Server) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 200.), RuntimeConfig::default(), server);
    page.handle_command(PageCommand::Navigate { url: "https://page.test/".into() }, &mut FixedTextMeasurer);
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
    page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
    value.expect("eval result")
}

fn wait_for(page: &mut PageSession, source: &str, expected: &str) {
    let deadline = Instant::now() + WAIT;
    let mut seen = eval(page, source);
    while seen != expected && Instant::now() < deadline {
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
        seen = eval(page, source);
    }
    assert_eq!(seen, expected, "{source}");
}

#[test]
fn thousands_of_actions_queued_in_one_turn_all_run() {
    let mut page = page(Server::default());
    eval(&mut page, "globalThis.done = 0; for (let i = 0; i < 1500; i++) fetch('data:,x').then(() => done++); 0");
    wait_for(&mut page, "done", "1500");
}

#[test]
fn object_and_embed_name_themselves_and_an_object_shows_its_content_on_404() {
    let server = Server::default();
    let mut page = page(server.clone());
    eval(&mut page, "document.body.innerHTML = '<object id=o data=missing.html><div style=width:21px;height:4px id=f></div></object>\
        <embed src=embedded.html><iframe src=framed.html></iframe>';\
        globalThis.seen = ''; o.onerror = () => seen += 'error'; o.onload = () => seen += 'load'; 0");
    wait_for(&mut page, "[seen, o.contentDocument, f.getBoundingClientRect().width].join()", "error,,21");
    let requests = server.0.lock().unwrap().clone();
    for (path, dest) in [("missing.html", "object"), ("embedded.html", "embed"), ("framed.html", "iframe")] {
        assert!(requests.iter().any(|(p, d)| p == path && d == dest), "{path}: {requests:?}");
    }
}

#[test]
fn a_shadow_tree_loads_its_linked_and_imported_sheets() {
    let mut page = page(Server::default());
    eval(&mut page, "const host = document.body.appendChild(document.createElement('div'));\
        globalThis.root = host.attachShadow({ mode: 'open' });\
        root.innerHTML = '<link rel=stylesheet href=box.css><style>@import \"more.css\"; .imported { height: 3px }</style>\
            <div class=linked></div><div class=imported></div>';\
        globalThis.outside = document.body.appendChild(document.createElement('div')); outside.className = 'linked'; 0");
    wait_for(&mut page, "[...root.querySelectorAll('div'), outside].map(e => getComputedStyle(e).width).join()", "31px,32px,384px");
}

#[test]
fn a_namespace_selector_tells_svg_from_html() {
    let mut page = page(Server::default());
    assert_eq!(eval(&mut page, "document.body.innerHTML = '<style>@namespace s url(http://www.w3.org/2000/svg);\
        s|a { color: rgb(1, 2, 3) }</style><a id=h>h</a><svg><a id=v></a></svg>';\
        [h, v].map(e => getComputedStyle(e).color).join(';')"), "rgb(0, 0, 0);rgb(1, 2, 3)");
}
