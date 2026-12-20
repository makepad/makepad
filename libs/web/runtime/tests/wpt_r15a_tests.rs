#![forbid(unsafe_code)]
//! `ImageData`'s accessors and clone, XML references, `document.domain` of made documents and
//! the type of a `blob:` response.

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
fn image_data_is_read_through_its_prototype_and_clones() {
    let mut page = page();
    assert_eq!(eval(&mut page, "const i = new ImageData(new Uint8ClampedArray([1, 2, 3, 4]), 1, 1, { colorSpace: 'display-p3' });\
        const c = structuredClone(i);\
        [Object.keys(i).length, typeof Object.getOwnPropertyDescriptor(ImageData.prototype, 'data').get,\
         c instanceof ImageData, c.width, c.colorSpace, c.data.join(' '), c.data !== i.data].join()"),
        "0,function,true,1,display-p3,1 2 3 4,true");
}

#[test]
fn xml_needs_whole_references_and_a_made_document_has_its_makers_domain() {
    let mut page = page();
    assert_eq!(eval(&mut page, "const parse = s => new DOMParser().parseFromString(s, 'text/xml').documentElement.localName;\
        [parse('<x>&amp</x>'), parse('<x a=\\'& b\\'/>'), parse('<x>&amp;&#38;&#x26;</x>'), new Document().domain].join()"),
        "parsererror,parsererror,x,page.test");
}

#[test]
fn a_blob_type_that_is_no_mime_type_is_not_sent() {
    let mut page = page();
    eval(&mut page, "globalThis.seen = 'pending';\
        fetch(URL.createObjectURL(new Blob([], { type: 'invalid' }))).then(r => seen = '[' + r.headers.get('Content-Type') + ']'); 0");
    let deadline = Instant::now() + WAIT;
    while eval(&mut page, "seen") == "pending" && Instant::now() < deadline {
        page.poll(&mut FixedTextMeasurer);
        std::thread::yield_now();
    }
    assert_eq!(eval(&mut page, "seen"), "[]");
}
