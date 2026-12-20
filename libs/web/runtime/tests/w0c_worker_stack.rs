//! Script that recurses without end in a worker: a `RangeError` the script can catch, never the end
//! of the process, with room left for ordinary recursion. The workers start the way the browser
//! starts them, from a page on a site's thread, which gives its own pages more native stack.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{
    BrowserServicesHandle, PageSession, RuntimeConfig, SiteCommand, SiteEvent, SiteTransport, SiteTransportConfig,
    ThreadSiteTransport,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

const VIEW: Size = Size::new(400., 300.);

/// Every level is a coercion that runs script, so it nests on the thread's native stack and only
/// that ends it. The answer: what endless recursion threw, how deep it got, and what `levels` of
/// ordinary recursion add up to.
const PROBE: &str = r#"
    const sum = n => n === 0 ? 0 : n + +{ valueOf: () => sum(n - 1) };
    const probe = levels => {
        let depth = 0, thrown = 'nothing';
        const endless = { valueOf() { depth++; return +endless; } };
        try { +endless; } catch (e) { thrown = e instanceof RangeError ? e.message : String(e); }
        return [thrown, depth, sum(levels)].join('|');
    };
"#;

fn session(viewport: Size, config: RuntimeConfig) -> PageSession {
    let mut mock = MockTransport::default();
    for (path, mime, body) in [
        ("/", "text/html", "<!doctype html><body></body>".to_string()),
        ("/worker.js", "text/javascript", format!("{PROBE} onmessage = e => postMessage(probe(e.data));")),
        ("/sw.js", "text/javascript", format!("{PROBE} onmessage = e => e.ports[0].postMessage(probe(e.data));")),
    ] {
        let mut response = RawHttpResponse::new(200, body.into_bytes());
        response.headers = vec![("content-type".into(), mime.into())];
        mock.insert("GET", &Url::parse(&format!("https://app.example{path}")).unwrap(), response);
    }
    PageSession::with_transport(viewport, config, mock)
}

/// What the probe answers in a dedicated and in a service worker, twice each, of a page on a site
/// thread of `stack_size` bytes whose configuration allows script `limit` bytes of native stack:
/// the depths. Every answer has to have caught the overflow and then have added up `levels`.
fn depths(stack_size: usize, limit: usize, levels: u32) -> Vec<u32> {
    let services = BrowserServicesHandle::from_config(RuntimeConfig {
        max_native_stack_bytes: limit,
        // The native stack alone ends the recursion.
        max_call_depth: 1 << 20,
        ..Default::default()
    });
    let config = SiteTransportConfig { services, stack_size, create_session: session, ..Default::default() };
    let site = ThreadSiteTransport::spawn(config, Box::new(FixedTextMeasurer)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let eval = |source: &str| loop {
        match site.try_recv() {
            Some(SiteEvent::Page { event: PageEvent::EvalResult { ok, value, .. }, .. }) => {
                assert!(ok, "{value}");
                return value;
            }
            Some(SiteEvent::Crashed { reason, .. }) => panic!("the site ended: {reason}"),
            Some(_) => {}
            None => {
                assert!(Instant::now() < deadline, "no answer to {source}");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    };
    let ask = |source: &str| {
        site.send(SiteCommand::Page { tab_id: 1, cmd: PageCommand::EvalJs { id: 1, source: source.into() } }).unwrap();
        eval(source)
    };
    site.send(SiteCommand::OpenTab { tab_id: 1, url: "https://app.example/".into(), viewport: VIEW, dpi: 1., dark: false, network_tools_open: false }).unwrap();
    while ask("location.href + document.readyState") != "https://app.example/complete" {}
    ask(&format!("window.levels = {levels}"));
    ask(r#"
        window.log = [];
        (async () => {
            const dedicated = new Worker('/worker.js');
            for (let i = 0; i < 2; i++) {
                log.push(await new Promise((done, fail) => {
                    dedicated.onmessage = e => done(e.data);
                    dedicated.onerror = e => fail(e.message);
                    dedicated.postMessage(levels);
                }));
            }
            await navigator.serviceWorker.register('/sw.js');
            const service = (await navigator.serviceWorker.ready).active;
            for (let i = 0; i < 2; i++) {
                const { port1, port2 } = new MessageChannel();
                log.push(await new Promise(done => { port1.onmessage = e => done(e.data); service.postMessage(levels, [port2]); }));
            }
        })().catch(e => log.push('failed: ' + e, '', '', ''));
        0
    "#);
    while ask("String(log.length >= 4)") != "true" { std::thread::sleep(Duration::from_millis(2)); }
    ask("log.join('\\n')").lines().map(|answer| {
        let [thrown, depth, sum] = answer.split('|').collect::<Vec<_>>()[..] else { panic!("{answer}") };
        assert_eq!((thrown, sum), ("Maximum call stack size exceeded", &*(levels * (levels + 1) / 2).to_string()));
        depth.parse().unwrap()
    }).collect()
}

#[test]
fn endless_recursion_in_a_worker_is_a_range_error_and_moderate_recursion_works() {
    let standard = SiteTransportConfig::default().stack_size;
    let usual = depths(standard, RuntimeConfig::default().max_native_stack_bytes, 100);
    // A roomier site thread gives its workers no more than their own threads have.
    depths(64 << 20, 48 << 20, 100);
    // A limit below the default is the caller's own: neither the site nor its workers raise it.
    let strict = depths(standard, 640 << 10, 10);
    assert_eq!((usual.len(), strict.len()), (4, 4));
    for (usual, strict) in usual.iter().zip(&strict) {
        assert!(strict * 2 < *usual, "{strict} levels in 640 KiB, {usual} in a worker's own allowance");
    }
}
