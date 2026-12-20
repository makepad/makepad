#![forbid(unsafe_code)]
//! Location's fixed prototype and the body of a `data:` fetch.

use makepad_web_net::{NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);

struct Server;

impl NetTransport for Server {
    fn round_trip(&self, _: &RawHttpRequest, _: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let mut res = RawHttpResponse::new(200, &b"<!doctype html><body></body>"[..]);
        res.headers.push(("Content-Type".into(), "text/html".into()));
        Ok(res)
    }
}

fn page() -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 200.), RuntimeConfig::default(), Server);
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

#[test]
fn location_keeps_its_prototype() {
    let mut page = page();
    assert_eq!(eval(&mut page, "let r; try { Object.setPrototypeOf(location, {}); r = 'changed' } catch (e) { r = e.name }\
        [r, Reflect.setPrototypeOf(location, {}), Object.getPrototypeOf(location) === Location.prototype].join()"), "TypeError,false,true");
}

#[test]
fn a_data_url_does_not_wait_for_a_request_body() {
    let mut page = page();
    eval(&mut page, "globalThis.seen = '';\
        fetch('data:,hello', { method: 'POST', body: new ReadableStream({}), duplex: 'half' })\
            .then(r => r.text()).then(t => seen = t, e => seen = e.name); 0");
    let deadline = Instant::now() + WAIT;
    while eval(&mut page, "seen") == "" && Instant::now() < deadline {
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
    assert_eq!(eval(&mut page, "seen"), "hello");
}
