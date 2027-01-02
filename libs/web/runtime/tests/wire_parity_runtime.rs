//! Document navigation through the input, fetch-worker and JavaScript entry points.
#![forbid(unsafe_code)]
use makepad_web_net::{
    MockTransport, NetError, NetLimits, NetTiming, NetTransport, RawHttpRequest, RawHttpResponse,
    Url, BROWSER_USER_AGENT, SAFARI_USER_AGENT,
};
use makepad_web_runtime::{AiSettleOptions, AiWaitCondition, PageSession, RuntimeConfig, RuntimeEvent, WireProfile};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;
use std::time::Duration;

const HOME: &str = "https://wire.test/";

struct TimedMock(Arc<MockTransport>, Option<std::sync::mpsc::Sender<()>>);

impl NetTransport for TimedMock {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let response = self.0.round_trip(req, limits)?;
        if req.method == "OPTIONS" {
            if let Some(sent) = &self.1 { sent.send(()).unwrap(); }
        }
        Ok(response)
    }

    fn round_trip_timed(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        let response = self.round_trip(req, limits)?;
        Ok((response, NetTiming {
            dns_us: 12_000, tcp_us: 18_000, tls_us: 25_000, ttfb_us: 40_000,
            download_us: 15_000, total_us: 110_000, conn_id: 1, tls_version: 0x0304, tls_cipher: 0x1301, ..NetTiming::default()
        }))
    }
}

fn tab(config: RuntimeConfig, mock: MockTransport) -> (PageSession, Arc<MockTransport>) {
    let mock = Arc::new(mock);
    let page = PageSession::with_buffered_transport(Size::new(480., 320.), config, TimedMock(mock.clone(), None));
    (page, mock)
}

fn eval(tab: &mut PageSession, source: &str) -> String {
    let command = PageCommand::EvalJs { id: 1, source: source.into() };
    tab.handle_command(command, &mut FixedTextMeasurer).into_iter().find_map(|e| {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
            assert!(ok, "eval failed: {value}");
            Some(value)
        } else { None }
    }).unwrap()
}

fn idle(tab: &mut PageSession) {
    tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    assert!(!tab.is_loading());
}

fn settle_fetch(tab: &mut PageSession) {
    let (report, _) = tab.a11y_wait_blocking(
        &AiWaitCondition::Settled,
        AiSettleOptions { timeout_ms: 1000, quiet_ms: 0, ignore_continuous_anims: true, max_raf_ticks: 2 },
        &mut FixedTextMeasurer,
    );
    assert!(report.settled, "{report:?}");
}

fn enter(tab: &mut PageSession) {
    tab.handle_command(PageCommand::Input(WebInputEvent::KeyDown {
        key: "Enter".into(), code: "Enter".into(), shift: false, ctrl: false, alt: false, meta: false,
    }), &mut FixedTextMeasurer);
}

fn header<'a>(req: &'a RawHttpRequest, name: &str) -> Option<&'a str> {
    req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

#[test]
fn frame_navigation_milestones_follow_the_frame_document() {
    let (mut page, _) = tab(RuntimeConfig::default(), MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: HOME.into(), html: "<body>".into() }, &mut FixedTextMeasurer);
    idle(&mut page);
    assert_eq!(eval(&mut page, r#"
        var f = document.createElement('iframe');
        f.srcdoc = `<script>
            var t = performance.timing, parsed = t.domInteractive, dcl, loaded;
            document.addEventListener('DOMContentLoaded', () => {
                dcl = t.domContentLoadedEventStart > 0 && t.domContentLoadedEventEnd === 0;
            });
            addEventListener('load', () => { loaded = t.loadEventStart > 0 && t.loadEventEnd === 0; });
        </script>`;
        document.body.appendChild(f);
        performance.timing.loadEventEnd > 0
    "#), "true");
    idle(&mut page);
    assert_eq!(eval(&mut page, r#"
        var child = f.contentWindow, t = child.performance.timing;
        var nav = child.performance.getEntriesByType('navigation')[0];
        [child.t === t, child.parsed, child.dcl, child.loaded,
         t.domInteractive > 0 && t.domContentLoadedEventEnd >= t.domInteractive,
         t.loadEventEnd >= t.domComplete && t.domComplete >= t.domContentLoadedEventEnd,
         Math.abs(child.performance.timeOrigin + nav.loadEventEnd - t.loadEventEnd) <= 1].join()
    "#), "true,0,true,true,true,true,true");
}

#[test]
fn async_form_submit_after_keydown_preserves_sec_fetch_user() {
    let mut mock = MockTransport::default();
    let mut download = RawHttpResponse::new(200, vec![1]);
    // Keep the initiating document installed to distinguish consumption from a document reset.
    download.headers.push(("Content-Disposition".into(), "attachment".into()));
    mock.insert("POST", &Url::parse("https://wire.test/search").unwrap(), download);
    let (mut tab, mock) = tab(RuntimeConfig::default(), mock);
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(),
        html: "<form method=post action=/search id=f><input id=q name=q></form>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, "var form=document.getElementById('f'), input=document.getElementById('q'); input.focus();
        var mode='async', submits=0;
        input.addEventListener('keydown', e => {
            if (mode !== 'default') e.preventDefault();
            if (mode === 'async') setTimeout(() => form.submit(), 0);
        });
        form.addEventListener('submit', e => {
            ++submits; e.preventDefault(); setTimeout(() => form.submit(), 0);
        })");
    let check = |count, expected| {
        let requests = mock.requests();
        assert_eq!(requests.len(), count, "one request per navigation");
        let req = requests.last().unwrap();
        assert_eq!(req.url.path(), "/search");
        assert_eq!(header(req, "sec-fetch-user"), expected);
    };
    enter(&mut tab);
    tab.advance_time(Duration::from_millis(1), false, &mut FixedTextMeasurer);
    idle(&mut tab);
    check(1, Some("?1"));
    eval(&mut tab, "form.submit()");
    idle(&mut tab);
    check(2, None);

    eval(&mut tab, "mode='expire'");
    enter(&mut tab);
    tab.advance_time(Duration::from_secs(6), false, &mut FixedTextMeasurer);
    eval(&mut tab, "form.submit()");
    idle(&mut tab);
    check(3, None);

    eval(&mut tab, "mode='default'");
    enter(&mut tab);
    tab.advance_time(Duration::from_millis(1), false, &mut FixedTextMeasurer);
    idle(&mut tab);
    assert_eq!(eval(&mut tab, "submits"), "1", "the native submit event ran and was canceled");
    check(4, Some("?1"));
}

#[test]
fn safari_profile_navigator_hides_chromium_only_apis() {
    // A stock user agent of the other profile follows the wire profile.
    let safari = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.3 Safari/605.1.15";
    let chrome = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";
    for (config, expected) in [(RuntimeConfig::safari_macos(), safari),
        (RuntimeConfig { wire_profile: WireProfile::SafariMacOs, ..Default::default() }, safari),
        (RuntimeConfig { wire_profile: WireProfile::SafariMacOs, ..RuntimeConfig::makepad() }, safari),
        (RuntimeConfig { wire_profile: WireProfile::ChromiumMacOs, user_agent: SAFARI_USER_AGENT.into(), ..Default::default() }, BROWSER_USER_AGENT),
        (RuntimeConfig::chromium_macos(), chrome)] {
        let chromium = config.wire_profile == WireProfile::ChromiumMacOs;
        let mut mock = MockTransport::default();
        let html = b"<script>var retained = performance.timing, duringParse = retained.domInteractive;
            var duringDcl, duringLoad;
            document.addEventListener('DOMContentLoaded', () => { duringDcl = performance.timing.domContentLoadedEventEnd });
            addEventListener('load', () => { duringLoad = performance.timing.loadEventEnd });</script>";
        let mut response = RawHttpResponse::new(200, html.as_slice());
        response.headers.push(("Content-Type".into(), "text/html".into()));
        mock.insert("GET", &Url::parse(HOME).unwrap(), response);
        let (mut tab, mock) = tab(config, mock);
        tab.handle_command(PageCommand::Navigate { url: HOME.into() }, &mut FixedTextMeasurer);
        idle(&mut tab);
        assert_eq!(header(&mock.requests()[0], "user-agent"), Some(expected));
        assert_eq!(eval(&mut tab, "navigator.userAgent"), expected);
        let identity = if chromium {
            "navigator.deviceMemory === 8 && navigator.connection.effectiveType === '4g' && navigator.vendor === 'Google Inc.'"
        } else {
            "navigator.deviceMemory === undefined && navigator.connection === undefined && navigator.vendor === 'Apple Computer, Inc.'"
        };
        assert_eq!(eval(&mut tab, identity), "true");
        assert_eq!(eval(&mut tab, "var t=performance.timing; [t.domainLookupEnd-t.domainLookupStart,
            t.connectEnd-t.connectStart, t.secureConnectionStart-t.connectStart, t.responseStart-t.requestStart,
            t.responseEnd-t.responseStart, t.domLoading-t.navigationStart, t.redirectStart, t.redirectEnd].join()"),
            "12,43,18,40,15,110,0,0");
        assert_eq!(eval(&mut tab, "[duringParse,duringDcl,duringLoad].join()"), "0,0,0");
        assert_eq!(eval(&mut tab, "retained === t && t instanceof PerformanceTiming &&
            retained.loadEventEnd > 0 && retained.toJSON().loadEventEnd === t.loadEventEnd &&
            performance.measure('load', 'navigationStart', 'loadEventEnd').duration === t.loadEventEnd - t.navigationStart"), "true");
        assert_eq!(eval(&mut tab, "t.navigationStart > 0 && t.navigationStart <= t.domLoading &&
            t.domLoading <= t.domInteractive && t.domInteractive <= t.domContentLoadedEventStart &&
            t.domContentLoadedEventStart <= t.domContentLoadedEventEnd && t.domContentLoadedEventEnd <= t.domComplete &&
            t.domComplete <= t.loadEventStart && t.loadEventStart <= t.loadEventEnd"), "true");
    }
}

#[test]
fn cross_site_binary_fetch_sends_the_selected_bytes_after_preflight() {
    let url = Url::parse("https://media.test/chunk").unwrap();
    let mut mock = MockTransport::default();
    let mut preflight = RawHttpResponse::new(204, vec![]);
    preflight.headers = vec![
        ("access-control-allow-origin".into(), "*".into()),
        ("access-control-allow-methods".into(), "POST".into()),
        ("access-control-allow-headers".into(), "Content-Type".into()),
    ];
    mock.insert("OPTIONS", &url, preflight);
    let mut response = RawHttpResponse::new(200, vec![7, 0, 254]);
    response.headers.push(("access-control-allow-origin".into(), "*".into()));
    mock.insert("POST", &url, response);
    let (mut tab, mock) = tab(RuntimeConfig::default(), mock);
    tab.handle_command(PageCommand::LoadHtml {
        base_url: format!("{HOME}watch?item=1"),
        html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, r#"
        var received = '', bytes = new Uint8Array([99, 0, 5, 255, 99]);
        fetch('https://media.test/chunk', {
            method: 'POST', headers: {'Content-Type':'application/octet-stream'},
            body: bytes.subarray(1, 4)
        }).then(r => r.arrayBuffer()).then(b => received = new Uint8Array(b).join(','));
        bytes.fill(0);
    "#);
    settle_fetch(&mut tab);
    let requests = mock.requests();
    let [options, post] = requests.as_slice() else { panic!("expected exactly one preflight and one upload") };
    assert_eq!(options.method, "OPTIONS");
    assert_eq!(header(options, "access-control-request-headers"), Some("content-type"));
    assert_eq!(header(options, "access-control-request-method"), Some("POST"));
    assert!(options.body.is_empty());
    assert_eq!(post.method, "POST");
    assert_eq!(header(post, "content-type"), Some("application/octet-stream"));
    assert_eq!(post.body, [0, 5, 255]);
    for req in [options, post] {
        assert_eq!(req.url.to_string(), url.to_string());
        assert_eq!(header(req, "origin"), Some("https://wire.test"));
        assert_eq!(header(req, "referer"), Some(HOME));
        assert_eq!(header(req, "cookie"), None);
    }
    assert_eq!(eval(&mut tab, "received"), "7,0,254");
}

#[test]
fn fetch_stream_upload_preserves_queued_and_async_chunks_after_request_transfer() {
    let url = Url::parse("https://media.test/chunk").unwrap();
    let mut mock = MockTransport::default();
    for (method, status, body) in [("OPTIONS", 204, vec![]), ("POST", 200, (0..121).collect())] {
        let mut reply = RawHttpResponse::new(status, body);
        reply.headers.push(("access-control-allow-origin".into(), "*".into()));
        mock.insert(method, &url, reply);
    }
    let mock = Arc::new(mock);
    let (sent, preflight) = std::sync::mpsc::channel();
    let mut tab = PageSession::with_transport(Size::new(480., 320.), RuntimeConfig::default(), TimedMock(mock.clone(), Some(sent)));
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(), html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, r#"
        var result = 'pending', release;
        const gate = new Promise(resolve => release = resolve);
        const stream = new ReadableStream({
            start(c) { c.enqueue(new Uint8Array([99,0,254,99]).subarray(1,3)); },
            async pull(c) { await gate; c.enqueue(new Uint8Array([7,255])); c.close(); }
        });
        const input = new Request('https://media.test/chunk', {method:'POST', body:stream, duplex:'half'});
        const request = new Request(input);
        fetch(request).then(async response => {
            const reader = response.body.getReader({mode:'byob'});
            const bytes = [];
            for (;;) {
                const part = await reader.read(new Uint8Array(new ArrayBuffer(16), 2, 11));
                if (part.done) break;
                bytes.push(...part.value);
            }
            result = bytes.length + '|' + bytes.every((v,i) => v === i);
        }).catch(e => result = String(e));
    "#);
    assert_eq!(eval(&mut tab, "[stream.locked,input.bodyUsed,request.bodyUsed].join()"), "true,true,true");
    // The preflight can finish before the producer closes. No POST may
    // reach this buffered endpoint until its last bytes are available.
    preflight.recv_timeout(Duration::from_secs(2)).unwrap();
    let early = mock.requests();
    assert_eq!(early.len(), 1);
    assert_eq!(early[0].method, "OPTIONS");
    assert!(early[0].body.is_empty());
    eval(&mut tab, "release()");
    settle_fetch(&mut tab);
    let requests = mock.requests();
    let [options, post] = requests.as_slice() else { panic!("expected preflight and upload, got {requests:?}") };
    assert_eq!(options.method, "OPTIONS");
    assert_eq!(header(options, "access-control-request-method"), Some("POST"));
    assert!(options.body.is_empty());
    assert_eq!(post.method, "POST");
    assert_eq!(post.body, [0, 254, 7, 255]);
    assert_eq!(eval(&mut tab, "result"), "121|true");
}

#[test]
fn fetch_stream_upload_abort_and_failure_never_submit_partial_bytes() {
    let (mut tab, mock) = tab(RuntimeConfig::default(), MockTransport::default());
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(), html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, r#"
        var result = 'pending', canceled = 0;
        const ac = new AbortController(), reason = {superseded:true};
        const upload = (body, options) => fetch('/segment',{method:'POST',body,duplex:'half',...options})
            .then(() => 'sent', e => e === reason ? 'aborted' : e.name);
        const producer = () => new ReadableStream({
            start(c) { c.enqueue(new Uint8Array([1])); },
            cancel(e) { if (e === reason) ++canceled; throw new Error('cancel failed'); }
        });
        const first = upload(producer(), {signal: ac.signal});
        ac.abort(reason);
        Promise.all([first, upload(producer(), {signal:ac.signal}),
            upload(new ReadableStream({pull(c) { c.error(new TypeError('producer failed')); }})),
            upload(new ReadableStream({start(c) { c.enqueue('not bytes'); c.close(); }})),
            upload(new ReadableStream(), {mode:'no-cors'}),
            upload(new ReadableStream(), {keepalive:true})
        ]).then(xs => result = [canceled, ...xs].join());
    "#);
    settle_fetch(&mut tab);
    assert_eq!(eval(&mut tab, "result"), "2,aborted,aborted,TypeError,TypeError,TypeError,TypeError");
    assert!(mock.requests().is_empty());
}

#[test]
fn fetch_stream_upload_redirects_distinguish_replayable_sources() {
    let mut mock = MockTransport::default();
    for status in [302, 303, 307] {
        let mut reply = RawHttpResponse::new(status, vec![]);
        reply.headers.push(("Location".into(), "/next".into()));
        mock.insert("POST", &Url::parse(&format!("{HOME}{status}")).unwrap(), reply);
    }
    for method in ["GET", "POST"] {
        mock.insert(method, &Url::parse(&format!("{HOME}next")).unwrap(), RawHttpResponse::new(200, vec![]));
    }
    let (mut tab, mock) = tab(RuntimeConfig::default(), mock);
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(), html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, r#"
        var result = 'pending';
        const upload = (path, redirect = 'follow') => fetch(path, {
            method:'POST', body:new Response('chunk').body, duplex:'half', redirect
        }).then(r => r.type, e => e.name);
        const bytes = new Request('/307', {method:'POST',body:'bytes'});
        void bytes.body;
        Promise.all([upload('/302'), upload('/307'), upload('/307','manual'),
            upload('/303'), fetch(bytes).then(r => r.type)]).then(xs => result = xs.join());
    "#);
    settle_fetch(&mut tab);
    assert_eq!(eval(&mut tab, "result"), "TypeError,TypeError,opaqueredirect,basic,basic");
    let requests = mock.requests();
    let mut next: Vec<_> = requests.iter().filter(|r| r.url.path() == "/next")
        .map(|r| (r.method.as_str(), r.body.as_slice())).collect();
    next.sort();
    assert_eq!(next, [("GET", &b""[..]), ("POST", &b"bytes"[..])]);
}

#[test]
fn abort_after_fetch_stops_the_unread_response_body() {
    let mut mock = MockTransport::default();
    let url = Url::parse("https://wire.test/segment").unwrap();
    mock.insert("POST", &url, RawHttpResponse::new(200, vec![7, 0, 254, 9]));
    let (mut tab, _) = tab(RuntimeConfig::default(), mock);
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(), html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    eval(&mut tab, r#"
        var result = 'pending';
        (async () => {
            const controller = new AbortController(), reason = {superseded: true};
            const response = await fetch('/segment', {method:'POST', body:new Uint8Array([1]), signal:controller.signal});
            const copy = response.clone(), complete = response.clone();
            const [canceled, branch] = response.clone().body.tee();
            const cancellation = canceled.cancel();
            const doneReader = complete.body.getReader();
            const all = (await doneReader.read()).value;
            const reader = response.body.getReader({mode:'byob'});
            const first = await reader.read(new Uint8Array(2));
            const outcome = p => p.then(() => 'delivered', e => e === reason ? 'aborted' : e.name);
            const closed = outcome(reader.closed);
            controller.abort(reason);
            const next = await outcome(reader.read(new Uint8Array(2)));
            await cancellation;
            const tee = await outcome(branch.getReader().read());
            const lateCopy = await outcome(copy.clone().text());
            const decoded = await outcome(copy.clone().textStream().getReader().read());
            const used = copy.bodyUsed;
            const unread = await outcome(copy.arrayBuffer());
            result = [all.join(),first.value.join(),next,await closed,used,unread,copy.bodyUsed,
                      await outcome(copy.bytes()),(await doneReader.read()).done,tee,lateCopy,
                      (await canceled.getReader().read()).done,decoded].join('|');
        })().catch(e => result = String(e));
    "#);
    settle_fetch(&mut tab);
    assert_eq!(eval(&mut tab, "result"), "7,0,254,9|7,0|aborted|aborted|false|aborted|true|TypeError|true|aborted|aborted|true|aborted");
}

#[test]
fn canceling_a_cloned_segment_upload_keeps_the_other_request_live() {
    let mut mock = MockTransport::default();
    mock.insert("POST", &Url::parse("https://wire.test/segment").unwrap(), RawHttpResponse::new(204, vec![]));
    let (mut tab, mock) = tab(RuntimeConfig::default(), mock);
    tab.handle_command(PageCommand::LoadHtml {
        base_url: HOME.into(), html: "<!doctype html><body></body>".into(),
    }, &mut FixedTextMeasurer);
    tab.set_stress_gc(true);
    eval(&mut tab, r#"
        var result = 'pending', producer, canceled = false;
        const body = new ReadableStream({
            start(c) { producer = c; c.enqueue(new Uint8Array([0,5])); },
            cancel() { canceled = true; }
        });
        const next = new Request('/segment', {method:'POST', body, duplex:'half'});
        const old = next.clone(), controller = new AbortController();
        const replaced = fetch(old, {signal:controller.signal}).catch(e => e);
        const live = fetch(next);
        controller.abort('replaced');
        Promise.all([replaced, live]).then(([reason, response]) => {
            result = [reason, response.status, canceled].join('|');
        }).catch(e => result = String(e));
    "#);
    assert!(mock.requests().is_empty());
    tab.collect_garbage();
    eval(&mut tab, "producer.enqueue(new Uint8Array([255,2,3]).subarray(0,2)); producer.close()");
    settle_fetch(&mut tab);
    assert_eq!(eval(&mut tab, "result"), "replaced|204|false");
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, [0,5,255,2]);
}
