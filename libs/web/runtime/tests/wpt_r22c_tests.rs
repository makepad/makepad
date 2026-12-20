#![forbid(unsafe_code)]
//! Events and history that browsing contexts share with each other.

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(3);
const HOME: &str = "https://home.test/";

fn page_with(body: &str, routes: &[(&str, &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    for (address, body) in [(HOME, body)].iter().chain(routes) {
        let mut res = RawHttpResponse::new(200, body.as_bytes());
        res.headers.push(("Content-Type".into(), "text/html".into()));
        mock.insert("GET", &Url::parse(address).unwrap(), res);
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), RuntimeConfig::default(), mock);
    page.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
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
    let until = Instant::now() + WAIT;
    loop {
        let value = eval(page, source);
        if value == expected { return; }
        assert!(Instant::now() < until, "{source} is {value}, not {expected}");
        page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(20));
    }
}

#[test]
fn a_storage_change_is_heard_by_the_other_same_origin_windows() {
    let child = "<script>localStorage.setItem('k', 'a'); localStorage.k = 'b'; localStorage.removeItem('k')</script>";
    let mut page = page_with(
        "<script>var heard = []; localStorage.clear(); \
         onstorage = e => heard.push([e.key, e.oldValue, e.newValue, e.url.slice(18), e.storageArea === localStorage].join(':'))</script>\
         <iframe src='/child'></iframe>",
        &[("https://home.test/child", child)],
    );
    wait_for(&mut page, "heard.join()", "k::a:child:true,k:a:b:child:true,k:b::child:true");
    // The window that changes the area hears nothing itself.
    eval(&mut page, "localStorage.setItem('own', '1')");
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(50));
    assert_eq!(eval(&mut page, "heard.length"), "3");
}

#[test]
fn a_frame_navigating_away_while_it_loads_announces_only_the_new_document() {
    let child = "<script>location.href = '/next'</script>";
    let mut page = page_with(
        "<script>var heard = []</script>\
         <iframe src='/child' onload='heard.push(this.contentWindow.location.pathname + history.length)'></iframe>",
        &[("https://home.test/child", child), ("https://home.test/next", "<p>next</p>")],
    );
    wait_for(&mut page, "heard.join()", "/next1");
}

#[test]
fn legacy_platform_objects_have_their_own_internal_methods() {
    let mut page = page_with("<select><option>a</select><div></div>", &[]);
    let source = "const s = document.querySelector('select'), extra = new Option('b');
        s[2] = extra;
        const d = document.querySelector('div').dataset;
        Object.defineProperty(d, 'k', {value: 'v', configurable: false});
        let threw = false; try { Object.defineProperty(s, '0', {get() {}}) } catch (e) { threw = e instanceof TypeError }
        [s[0].text, s[1].text, s[2] === extra, s.length, Object.keys(s).join(''),
         Object.getOwnPropertyDescriptor(s, '0').writable, d.k, threw, (s[0] = null, s.length),
         s instanceof HTMLSelectElement, s === document.querySelector('select')].join()";
    assert_eq!(eval(&mut page, source), "a,,true,3,012,true,v,true,2,true,true");
    // The handler outlives a collection.
    page.collect_garbage();
    let made = "const m = document.createElement('select'); let refused = false;
        try { Object.defineProperty(m, '0', {get: () => {}}) } catch (e) { refused = e instanceof TypeError }
        const before = Object.getOwnPropertyDescriptor(m, '0'); m.appendChild(new Option('c'));
        [refused, before, Object.getOwnPropertyDescriptor(m, '0')?.value === m.options[0]].join()";
    assert_eq!(eval(&mut page, made), "true,,true");
}
