#![forbid(unsafe_code)]
//! Element loads and their request metadata.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

/// Answers every address with an empty HTML page and records what was asked.
struct Server(Arc<Mutex<Vec<RawHttpRequest>>>);

impl NetTransport for Server {
    fn round_trip(&self, req: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.lock().unwrap().push(req.clone());
        if req.url.path() == "/slow" { std::thread::sleep(Duration::from_millis(50)); }
        let mut res = RawHttpResponse::new(200, &b"<!doctype html><body></body>"[..]);
        res.headers.push(("Content-Type".into(), "text/html".into()));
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

    /// The `Sec-Fetch-Dest` of the request for `path`, if one was made.
    fn destination(&self, path: &str) -> Option<String> {
        let requests = self.requests.lock().unwrap();
        let request = requests.iter().find(|r| r.url.path() == path)?;
        request.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("sec-fetch-dest")).map(|(_, v)| v.to_string())
    }
}

#[test]
fn image_inputs_and_hint_links_load() {
    let mut t = Tab::new();
    t.eval("globalThis.seen = '';\
        const i = document.createElement('input'); i.type = 'image'; document.body.append(i);\
        i.onload = i.onerror = () => seen = 'done'; i.setAttribute('src', '/input');\
        for (const rel of ['prefetch', 'icon']) {\
            const l = document.createElement('link'); l.rel = rel; l.href = '/' + rel; document.head.append(l);\
        } 0");
    // The answer is no picture, so the input's load ends in `error`.
    t.wait_for("seen", "done");
    // Neither hint blocks the input's event. Wait for both transfers and
    // verify that each made exactly one resource timing entry.
    t.wait_for("['/prefetch','/icon'].map(p => performance.getEntriesByName(location.origin+p, 'resource').length).join()", "1,1");
    assert_eq!(t.destination("/input").as_deref(), Some("image"));
    assert_eq!(t.destination("/prefetch").as_deref(), Some("empty"));
    assert_eq!(t.destination("/icon").as_deref(), Some("image"));
}

#[test]
fn a_frames_css_images_are_asked_for_before_its_load() {
    let mut t = Tab::new();
    t.eval("globalThis.seen = '';\
        const f = document.createElement('iframe'); f.srcdoc = '<style>\
        p { cursor: url(/cursor), auto } ul { list-style-image: url(/list) }\
        div { background-image: url(https://page.test/back) }</style><p></p><ul></ul><div></div>';\
        f.onload = () => seen = 'load'; document.body.append(f); 0");
    t.wait_for("seen", "load");
    for path in ["/cursor", "/list", "/back"] {
        assert_eq!(t.destination(path).as_deref(), Some("image"), "{path}");
    }
}

#[test]
fn a_written_document_follows_its_meta_refresh() {
    let mut t = Tab::new();
    t.eval("const f = document.createElement('iframe'); document.body.append(f);\
        const d = f.contentDocument; d.open();\
        d.write('<meta http-equiv=\"Refresh\" content=\"0; URL=/refreshed\">'); d.close(); 0");
    t.wait_for("document.querySelector('iframe').contentWindow.location.pathname", "/refreshed");
}

#[test]
fn a_control_left_open_to_the_end_of_the_document_blocks_its_form() {
    let mut t = Tab::new();
    t.eval("globalThis.seen = [];\
        for (const open of ['<textarea name=a>', '<select name=a><option>', '<textarea name=a></textarea>']) {\
            const f = document.createElement('iframe');\
            f.srcdoc = '<form action=\"/sent\"><input type=submit>' + open + 'rest';\
            f.onload = () => {\
                f.onload = null;\
                const form = f.contentDocument.querySelector('form');\
                form.onerror = () => seen.push('error');\
                form.onsubmit = e => { seen.push('submit'); e.preventDefault(); };\
                f.contentDocument.querySelector('[type=submit]').click();\
            };\
            document.body.append(f);\
        } 0");
    t.wait_for("[...seen].sort().join()", "error,error,submit");
}

#[test]
fn integrity_takes_unpadded_url_safe_digests() {
    let mut t = Tab::new();
    t.eval("globalThis.seen = '';\
        (async () => {\
            const body = '<!doctype html><body></body>';\
            const hash = await crypto.subtle.digest('SHA-256', new TextEncoder().encode(body));\
            const digest = btoa(String.fromCharCode(...new Uint8Array(hash)))\
                .replaceAll('+', '-').replaceAll('/', '_').replaceAll('=', '');\
            const res = await fetch('/checked', {integrity: 'sha256-' + digest});\
            seen = res.status;\
        })().catch(e => seen = e.message); 0");
    t.wait_for("seen", "200");
}

#[test]
fn a_beforeunload_string_cancels_only_its_own_event_class() {
    let mut t = Tab::new();
    t.eval("globalThis.seen = [];\
        for (const value of [false, true, 0, '', null]) {\
            window.onbeforeunload = () => value;\
            const e = document.createEvent('BeforeUnloadEvent'); e.initEvent('beforeunload', false, true);\
            dispatchEvent(e); seen.push(e.defaultPrevented + ':' + e.returnValue);\
        }\
        window.onbeforeunload = () => false;\
        const plain = new CustomEvent('beforeunload', { cancelable: true }); dispatchEvent(plain);\
        seen.push(plain.defaultPrevented); 0");
    assert_eq!(t.eval("seen.join()"), "true:false,true:true,true:0,true:,false:,false");
}

#[test]
fn an_xhr_timeout_counts_from_when_the_request_leaves() {
    let mut t = Tab::new();
    t.eval("globalThis.seen = '';\
        const x = new XMLHttpRequest(); x.open('GET', '/slow'); x.timeout = 400;\
        x.ontimeout = () => seen += 'timeout'; x.onload = () => seen += 'load'; x.send();\
        const start = performance.now(); while (performance.now() - start < 450) {} 0");
    t.wait_for("seen", "load");
}

#[test]
fn an_xml_documents_markup_closes_its_empty_elements() {
    let mut t = Tab::new();
    let markup = t.eval("const doc = new DOMParser().parseFromString('<a><b></b></a>', 'text/xml');\
        doc.documentElement.innerHTML + doc.documentElement.outerHTML");
    assert_eq!(markup, "<b/><a><b/></a>");
}
