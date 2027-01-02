//! DOM conformance: XPath evaluation, `Observable` and `reportError`.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

const URL: &str = "https://app.example/";

fn page() -> PageSession {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"<!doctype html><body></body>".to_vec());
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
fn lazy_interfaces_reflect_as_data_properties_without_running_user_accessors() {
    let mut p = page();
    assert_eq!(eval(&mut p, r#"
        const bad = () => { throw Error('not an initializer') };
        Object.defineProperty(window, 'testProperty', {get: bad});
        ['Subscriber', 'XPathExpression', 'Path2D'].every(key => {
            const d = Reflect.getOwnPropertyDescriptor(window, key);
            return !('get' in d) && !d.enumerable && d.configurable && d.writable &&
                typeof d.value === 'function' && d.value === window[key];
        }) && Object.getOwnPropertyDescriptor(window, 'testProperty').get === bad
    "#), "true");
}

#[test]
fn event_target_when_captures_the_window_realm_before_options() {
    let mut p = page();
    assert_eq!(eval(&mut p, r#"
        const frame = document.body.appendChild(document.createElement('iframe'));
        const w = frame.contentWindow, proto = w.Observable.prototype;
        w.Observable = undefined;
        const value = EventTarget.prototype.when.call(w, 'change', {
            get capture() { frame.remove(); return true }
        });
        Object.getPrototypeOf(value) === proto && proto !== Observable.prototype
    "#), "true");
}

#[test]
fn xpath_selects_nodes_in_document_order() {
    let mut p = page();
    let got = eval(&mut p, r#"
        document.body.innerHTML = '<ul><li id=a>one</li><li id=b class=x>two</li><li id=c>three</li></ul>';
        const all = document.evaluate('//li', document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE);
        const ids = [];
        for (let i = 0; i < all.snapshotLength; i++) ids.push(all.snapshotItem(i).id);
        const loose = document.createAttribute('data-loose');
        [ids.join(),
         document.evaluate('string(//li[@class="x"])', document).stringValue,
         document.evaluate('count(//li[position() < last()])', document).numberValue,
         document.evaluate('following::node()', loose, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE).snapshotLength,
         new XPathEvaluator().createExpression('name(/*)').evaluate(document, XPathResult.STRING_TYPE).stringValue,
        ].join('|');
    "#);
    assert_eq!(got, "a,b,c|two|2|0|html");
}

#[test]
fn observable_operators_and_abort_order() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const log = [];
        Observable.from([1, 2, 3, 4]).filter(v => v % 2 == 0).map(v => v * 10)
            .subscribe({next: v => log.push(v), complete: () => log.push('done')});
        const controller = new AbortController();
        controller.signal.addEventListener('abort', () => log.push('outer'));
        new Observable(subscriber => {
            subscriber.signal.addEventListener('abort', () => log.push('inner'));
            subscriber.addTeardown(() => log.push('teardown'));
        }).toArray({signal: controller.signal}).catch(() => {});
        controller.abort();
        let returned = '';
        const iterator = { next: () => ({done: false}), return: () => 1 };
        const stop = new AbortController();
        Observable.from({ [Symbol.iterator]: () => iterator })
            .subscribe({next: () => { try { stop.abort() } catch (e) { returned = e.name } }}, {signal: stop.signal});
        log.push(returned);
        log.join();
    "#);
    assert_eq!(got, "20,40,done,inner,teardown,outer,TypeError");
}

#[test]
fn report_error_places_the_error_and_window_event_target() {
    let mut p = page();
    let got = eval(&mut p, r#"
        const log = [];
        addEventListener('error', e => { log.push(e.error.message || e.error, e.lineno > 0); e.preventDefault(); });
        reportError(new Error('thrown'));
        reportError('plain');
        const button = document.createElement('button');
        log.push(button.customElementRegistry === customElements);
        log.join();
    "#);
    assert_eq!(got, "thrown,true,plain,true,true");
}
