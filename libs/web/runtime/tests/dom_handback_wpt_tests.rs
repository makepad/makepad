//! DOM conformance: the script clock, argument checks, `MutationRecord` and
//! legacy `mousewheel` listeners.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::time::Duration;

const URL: &str = "https://app.example/";

fn page() -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"<!doctype html><body style='margin:0'><div style='height:2000px'></div></body>".to_vec());
    response.headers = vec![("content-type".into(), "text/html".into())];
    mock.insert("GET", &Url::parse(URL).unwrap(), response);
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: URL.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

#[test]
fn reading_the_clock_does_not_advance_it() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const start = Date.now();
        while (Date.now() - start < 20) {}
        const from = performance.now();
        for (let i = 0; i < 20000; i++) performance.now();
        String(performance.now() - from < 5000);
    "#);
    assert_eq!(got, "true");
}

#[test]
fn argument_checks_and_mutation_records() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const log = [];
        for (const call of [() => document.lookupPrefix(), () => document.getElementsByTagName(),
                            () => document.body.childNodes.item()]) {
            try { call(); log.push('accepted') } catch (e) { log.push(e.name) }
        }
        const observer = new MutationObserver(() => {});
        observer.observe(document.body, {childList: true});
        document.body.append('x');
        const [record] = observer.takeRecords();
        log.push(Object.keys(record).length, record.type, record.addedNodes.length);
        log.join();
    "#);
    assert_eq!(got, "TypeError,TypeError,TypeError,0,childList,1");
}

#[test]
fn a_wheel_is_heard_as_mousewheel_when_nothing_takes_wheel() {
    let mut p = page();
    eval(&mut p, "const log = []; document.body.addEventListener('mousewheel', e => log.push(e.type, e.cancelable), {passive: true}); ''");
    p.handle_command(PageCommand::Input(WebInputEvent::Wheel { x: 10., y: 10., dx: 0., dy: 40. }), &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p, "log.join()"), "mousewheel,false");
}
