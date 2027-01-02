//! The Google Wiz / Closure core runtime: `MessageChannel`, `MessagePort` transfer,
//! `BroadcastChannel`, `PerformanceObserver` and Trusted Types.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{BroadcastHub, PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::{Duration, Instant};

fn load(url: &str, html: &str, config: RuntimeConfig) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(800., 600.), config, MockTransport::default());
    page.handle_command(PageCommand::LoadHtml { base_url: url.into(), html: html.into() }, &mut FixedTextMeasurer);
    turn(&mut page);
    page
}

/// A page at `url` fetched through `routes` (path, content type, extra headers, body).
fn navigate(config: RuntimeConfig, url: &str, routes: &[(&str, &str, &[(&str, &str)], &str)]) -> PageSession {
    let mut mock = MockTransport::default();
    for (address, mime, headers, body) in routes {
        let redirect = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("location"));
        let mut response = RawHttpResponse::new(if redirect { 302 } else { 200 }, body.as_bytes().to_vec());
        response.headers = [("content-type", *mime)].iter().chain(headers.iter()).map(|(k, v)| ((*k).into(), (*v).into())).collect();
        mock.insert("GET", &Url::parse(address).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(800., 600.), config, mock);
    page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    turn(&mut page);
    page
}

/// One event loop turn with no time passing: no timer clamp can be what delivers.
fn turn(page: &mut PageSession) {
    page.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => panic!("JS threw {value}\nsource:\n{source}"),
        _ => None,
    }).expect("EvalResult")
}

fn wait_for(page: &mut PageSession, expr: &str, want: &str) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while eval(page, expr) != want {
        assert!(Instant::now() < deadline, "timed out waiting for {expr} == {want} (got {})", eval(page, expr));
        page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_ready_port_yields_to_animation_and_keeps_its_fifo_runnable() {
    let mut page = load("https://messages.example/", "<body></body>", RuntimeConfig::default());
    eval(&mut page, r#"
        window.log = [];
        window.channel = new MessageChannel();
        channel.port1.onmessage = ({ data }) => {
            log.push(data);
            Promise.resolve().then(() => log.push('m' + data));
            if (data === 1) requestAnimationFrame(() => log.push('frame'));
            if (data === 2) channel.port2.postMessage(4);
        };
        for (let i = 1; i <= 3; ++i) channel.port2.postMessage(i);
    "#);
    turn(&mut page);
    assert_eq!(eval(&mut page, "log.join()"), "1,m1,frame");
    assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "1,m1,frame,2,m2,3,m3");
    assert_eq!(page.next_wakeup(), Some(Duration::ZERO), "the repost is ready for the next turn");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "1,m1,frame,2,m2,3,m3,4,m4");

    eval(&mut page, r#"
        window.second = new MessageChannel();
        second.port1.onmessage = ({ data }) => {
            log.push(data);
            if (data === "start") {
                channel.port2.postMessage(5);
                Promise.resolve().then(() => second.port2.postMessage("end"));
                setTimeout(() => log.push("timer"), 0);
            }
        };
        log.length = 0;
        second.port2.postMessage("start");
    "#);
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "start,timer");
    assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "start,timer,5,m5,end");

    // A hidden document receives no display ticks. Keep serving the port.
    page.set_visibility(false, &mut FixedTextMeasurer);
    eval(&mut page, "log.length = 0; channel.port2.postMessage(1); channel.port2.postMessage(3);");
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join()"), "1,m1,3,m3");
}

#[test]
fn a_pending_frame_allows_port_progress_between_display_ticks() {
    let mut page = load("https://messages.example/", "<body></body>", RuntimeConfig::default());
    eval(&mut page, r#"
        window.queue = new MessageChannel();
        window.log = [];
        requestAnimationFrame(() => log.push('frame'));
        queue.port1.onmessage = ({ data }) => log.push(data);
        for (let i = 1; i <= 3; ++i) queue.port2.postMessage(i);
    "#);
    for expected in ["1", "1,2"] {
        page.poll(&mut FixedTextMeasurer);
        assert_eq!(eval(&mut page, "log.join()"), expected);
        assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
    }
    turn(&mut page);
    assert_eq!(eval(&mut page, "log.join()"), "1,2,3,frame");
}

#[test]
fn a_port_backlog_runs_across_frames_without_waiting_for_a_timer() {
    let mut page = load("https://messages.example/", "<body></body>", RuntimeConfig::default());
    eval(&mut page, r#"
        window.queue = new MessageChannel();
        window.log = [];
        queue.port1.onmessage = ({ data }) => {
            log.push(data);
            if (data % 32 === 0) requestAnimationFrame(() => log.push('frame'));
        };
        for (let i = 0; i < 129; ++i) queue.port2.postMessage(i);
    "#);
    let mut expected = Vec::new();
    for i in 0..129 {
        expected.push(i.to_string());
        if i % 32 == 0 {
            assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
            turn(&mut page);
            expected.push("frame".to_owned());
            assert_eq!(eval(&mut page, "log.join()"), expected.join(","));
        }
    }
    assert_ne!(page.next_wakeup(), Some(Duration::ZERO));
}

#[test]
fn message_channel_wiz_next_tick_and_start_semantics() {
    let mut page = load("https://www.google.com/", "<!doctype html><body></body>", RuntimeConfig::default());
    assert_eq!(eval(&mut page, "[typeof MessageChannel, typeof MessagePort, String(new MessageChannel().port1 instanceof EventTarget)].join()"),
        "function,function,true");
    eval(&mut page, r#"
        window.log = [];
        window.ch = new MessageChannel();
        ch.port1.addEventListener('message', e => {
            log.push(e.data);
            Promise.resolve().then(() => log.push('m' + e.data));
        });
        ch.port2.postMessage(1); ch.port2.postMessage(2); ch.port2.postMessage(3);
    "#);
    turn(&mut page);
    assert_eq!(eval(&mut page, "log.join()"), "", "addEventListener alone does not start the port queue");
    eval(&mut page, "ch.port1.start()");
    turn(&mut page);
    assert_eq!(eval(&mut page, "log.join()"), "1,m1,2,m2,3,m3", "FIFO with a microtask checkpoint after each task");

    // Closure's goog.async.nextTick: `onmessage =` starts the port; delivery needs no timer.
    eval(&mut page, r#"
        window.ticks = [];
        window.c2 = new MessageChannel();
        c2.port1.onmessage = e => ticks.push(typeof e.data === 'object'
            ? [e.data.a.b, e.data.s.has(7), e.data.self === e.data, e.data.d.getTime(), e.data.big === 2n ** 70n, e.origin === '', e.ports.length].join(':')
            : e.data);
        c2.port2.postMessage('a');
        const o = { a: { b: 1 }, s: new Set([7]), d: new Date(5), big: 2n ** 70n };
        o.self = o;
        c2.port2.postMessage(o);
        c2.port2.postMessage('b');
    "#);
    assert_eq!(eval(&mut page, "ticks.join() + '|' + (typeof c2.port1.onmessage)"), "|function", "delivery is a later task");
    turn(&mut page);
    assert_eq!(eval(&mut page, "ticks.join()"), "a,1:true:true:5:true:true:0,b");
    eval(&mut page, "c2.port1.close(); c2.port2.postMessage('after-close')");
    turn(&mut page);
    assert_eq!(eval(&mut page, "ticks.length"), "3", "a closed port receives nothing");
}

#[test]
fn ports_that_only_lead_to_each_other_are_collected() {
    let mut page = load("https://www.google.com/", "<!doctype html><body></body>", RuntimeConfig::default());
    eval(&mut page, r#"
        window.log = [];
        const open = name => {
            const { port1, port2 } = new MessageChannel();
            port1.onmessage = e => log.push(name + e.data);
            port2.onmessage = () => {};
            return [port1, port2];
        };
        window.alone = open('alone').map(port => new WeakRef(port));
        window.held = open('held')[1];
        open('waiting')[1].postMessage(1);
        0
    "#);
    page.collect_garbage();
    turn(&mut page);
    page.collect_garbage();
    assert_eq!(eval(&mut page, "alone.map(ref => ref.deref()).join()"), ",", "nothing can post to either");
    eval(&mut page, "held.postMessage(2)");
    turn(&mut page);
    assert_eq!(eval(&mut page, "log.join()"), "waiting1,held2", "a message on its way and a port in hand keep theirs");
}

#[test]
fn message_port_transfer_across_iframe_and_arraybuffer_detach() {
    let html = r#"<!doctype html><body>
        <iframe id="f" srcdoc="<!doctype html><script>
            window.addEventListener('message', e => {
                e.target.got = e.data.ab.byteLength + ':' + e.ports.length + ':' + (e.ports[0] instanceof MessagePort);
                const port = e.ports[0];
                port.onmessage = m => port.postMessage('pong:' + m.data);
                port.postMessage('ready');
            });
            window.ready = true;
        </script>"></iframe></body>"#;
    let mut page = load("https://docs.google.com/", html, RuntimeConfig::default());
    wait_for(&mut page, "String(!!(frames[0] && frames[0].ready))", "true");
    let sent = eval(&mut page, r#"
        window.log = [];
        window.ch = new MessageChannel();
        ch.port1.onmessage = e => log.push(e.data);
        const ab = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]).buffer;
        frames[0].postMessage({ ab }, '*', [ch.port2, ab]);
        const err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        [ab.byteLength,
         err(() => frames[0].postMessage(null, '*', [ch.port2])),
         err(() => ch.port1.postMessage(null, [ch.port1])),
         err(() => ch.port1.postMessage({ p: new MessageChannel().port1 })),
         err(() => structuredClone(ab, { transfer: [ab] }))].join()
    "#);
    assert_eq!(sent, "0,DataCloneError,DataCloneError,DataCloneError,DataCloneError",
        "buffer detached, port2 neutered, self-transfer and untransferred ports refused");
    wait_for(&mut page, "log.join()", "ready");
    assert_eq!(eval(&mut page, "frames[0].got"), "8:1:true");
    eval(&mut page, "ch.port1.postMessage('ping'); ch.port2.postMessage('from-neutered')");
    wait_for(&mut page, "log.join()", "ready,pong:ping");
    let moved = eval(&mut page, r#"
        const c = new MessageChannel();
        const copy = structuredClone({ port: c.port1 }, { transfer: [c.port1] });
        [copy.port instanceof MessagePort, copy.port !== c.port1].join()
    "#);
    assert_eq!(moved, "true,true", "structuredClone moves a port into a fresh wrapper");
}

#[test]
fn broadcast_channel_cross_tab_same_origin_and_opaque_isolation() {
    let hub = BroadcastHub::new();
    let config = || RuntimeConfig { broadcast_hub: Some(hub.clone()), ..RuntimeConfig::default() };
    let html = "<!doctype html><body></body>";
    let mut tabs = [
        load("https://accounts.google.com/a", html, config()),
        load("https://accounts.google.com/b", html, config()),
        load("https://evil.test/", html, config()),
        load("data:text/html,x", html, config()),
    ];
    for tab in tabs.iter_mut() {
        eval(tab, "window.log = []; window.bc = new BroadcastChannel('auth'); bc.onmessage = e => log.push(e.data + '@' + e.origin);");
    }
    eval(&mut tabs[0], "window.bc2 = new BroadcastChannel('auth'); bc2.onmessage = e => log.push('bc2:' + e.data); window.other = new BroadcastChannel('else'); other.onmessage = e => log.push('wrong-name');");
    eval(&mut tabs[0], "bc.postMessage('hello')");
    eval(&mut tabs[2], "bc.postMessage('evil')");
    eval(&mut tabs[3], "bc.postMessage('opaque')");
    for tab in tabs.iter_mut() { turn(tab); }
    let logs: Vec<String> = tabs.iter_mut().map(|t| eval(t, "log.join()")).collect();
    assert_eq!(logs[0], "bc2:hello", "the sender object never hears itself; its sibling in the document does");
    assert_eq!(logs[1], "hello@https://accounts.google.com", "same origin, other tab");
    assert_eq!(logs[2], "", "another origin hears nothing");
    assert_eq!(logs[3], "", "an opaque origin hears nothing and reaches no one");
    assert_eq!(eval(&mut tabs[1], "bc.name"), "auth");

    eval(&mut tabs[1], "bc.close()");
    assert_eq!(eval(&mut tabs[1], "(() => { try { bc.postMessage(1); return 'ok'; } catch (e) { return e.name; } })()"), "InvalidStateError");
    eval(&mut tabs[0], "bc.postMessage('again')");
    for tab in tabs.iter_mut() { turn(tab); }
    assert_eq!(eval(&mut tabs[1], "log.join()"), "hello@https://accounts.google.com", "close() stops delivery");
    assert_eq!(eval(&mut tabs[0], "log.join()"), "bc2:hello,bc2:again");
}

#[test]
fn performance_observer_buffered_mark_measure_resource_navigation_paint_longtask() {
    let html = r#"<!doctype html><title>t</title><body><p>content</p>
        <script src="https://cdn.test/a.js"></script><script src="https://cdn.test/b.js"></script>
        <script src="https://cdn.test/c.js"></script></body>"#;
    let mut page = navigate(RuntimeConfig::default(), "https://www.google.com/", &[
        ("https://www.google.com/", "text/html", &[], html),
        ("https://cdn.test/a.js", "text/javascript", &[], "window.a = 1;"),
        ("https://cdn.test/b.js", "text/javascript", &[("timing-allow-origin", "*")], "window.b = 2;"),
        ("https://cdn.test/c.js", "text/plain", &[("location", "https://cdn2.test/c.js")], ""),
        ("https://cdn2.test/c.js", "text/javascript", &[("timing-allow-origin", "*")], "window.c = 4;"),
    ]);
    assert_eq!(eval(&mut page, "window.a + window.b + window.c"), "7");
    assert_eq!(eval(&mut page, "PerformanceObserver.supportedEntryTypes.join()"), "largest-contentful-paint,longtask,mark,measure,navigation,paint,resource");
    eval(&mut page, r#"
        window.seen = []; window.live = []; window.life = [];
        performance.mark('early');
        new PerformanceObserver(l => seen.push(...l.getEntries().map(e => e.entryType + ':' + e.name))).observe({ type: 'mark', buffered: true });
        window.o2 = new PerformanceObserver((l, obs) => live.push(l.getEntries().map(e => e.entryType + ':' + e.name).join('|') + ':' + (obs === o2)));
        o2.observe({ entryTypes: ['mark', 'measure'] });
        for (const type of ['navigation', 'paint']) {
            new PerformanceObserver(l => life.push(...l.getEntriesByType(type).map(e => type + ':' + e.name))).observe({ type, buffered: true });
        }
        performance.mark('a');
        performance.measure('a-to-now', 'a');
    "#);
    assert_eq!(eval(&mut page, "seen.length + live.length"), "0", "observer callbacks are tasks");
    turn(&mut page);
    assert_eq!(eval(&mut page, "seen.join()"), "mark:early,mark:a");
    assert_eq!(eval(&mut page, "live.join()"), "mark:a|measure:a-to-now:true");
    assert_eq!(eval(&mut page, "life.join()"), "navigation:https://www.google.com/,paint:first-paint,paint:first-contentful-paint");
    let nav = eval(&mut page, r#"
        const n = performance.getEntriesByType('navigation')[0];
        [n instanceof PerformanceNavigationTiming, n instanceof PerformanceEntry, n.type, n.startTime, n.domComplete >= n.domInteractive].join()
    "#);
    assert_eq!(nav, "true,true,navigate,0,true");
    let resources = eval(&mut page, r#"
        const r = name => performance.getEntriesByName(name, 'resource')[0];
        const [a, b] = [r('https://cdn.test/a.js'), r('https://cdn.test/b.js')];
        [a.initiatorType, a.transferSize, a.encodedBodySize, a.requestStart, a.responseEnd >= a.startTime, b.transferSize > 0, b.decodedBodySize].join()
    "#);
    assert_eq!(resources, "script,0,0,0,true,true,13", "no Timing-Allow-Origin zeroes the cross-origin details");
    // The last hop's `*` cannot grant the timing a hop before it withheld.
    assert_eq!(eval(&mut page, "const c = r('https://cdn.test/c.js'); [c.transferSize, c.decodedBodySize, c.requestStart].join()"), "0,0,0");
    let errors = eval(&mut page, r#"
        const err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        const o = new PerformanceObserver(() => {});
        [err(() => o.observe({ type: 'mark', entryTypes: ['mark'] })), err(() => o.observe({})),
         err(() => new PerformanceObserver(1)), err(() => { o.observe({ type: 'mark' }); o.observe({ entryTypes: ['mark'] }); }),
         o.takeRecords().length, JSON.stringify(performance.getEntriesByName('early')[0].toJSON().entryType)].join()
    "#);
    assert_eq!(errors, "TypeError,TypeError,TypeError,InvalidModificationError,0,\"mark\"");
}

#[test]
fn trusted_types_policies_default_policy_and_csp_sink_enforcement() {
    let mut open = load("https://mail.google.com/", "<!doctype html><body><div id=d></div></body>", RuntimeConfig::chromium_macos());
    let free = eval(&mut open, r#"
        const p = trustedTypes.createPolicy('goog#html', { createHTML: s => s.replace('x', 'y') });
        const t = p.createHTML('<b>x</b>');
        d.innerHTML = t;
        const fake = { [Symbol.toStringTag]: 'TrustedHTML', toString() { return '<i>' + '</i>'; } };
        const err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        [d.innerHTML, t instanceof TrustedHTML, trustedTypes.isHTML(t), String(t), JSON.stringify({ t }),
         trustedTypes.isHTML(fake), trustedTypes.isHTML(Object.create(TrustedHTML.prototype)), trustedTypes.isScript(t), trustedTypes.isScriptURL(t),
         trustedTypes.emptyHTML.toString() === '', trustedTypes.isHTML(trustedTypes.emptyHTML), err(() => new TrustedHTML()),
         p.name, trustedTypes.getPropertyType('div', 'innerHTML'), trustedTypes.getAttributeType('script', 'src'),
         (d.innerHTML = '<i>raw</i>', d.innerHTML), trustedTypes.defaultPolicy].join('|')
    "#);
    assert_eq!(free, "<b>y</b>|true|true|<b>y</b>|{\"t\":\"<b>y</b>\"}|false|false|false|false|true|true|TypeError|goog#html|TrustedHTML|TrustedScriptURL|<i>raw</i>|");

    let csp = "require-trusted-types-for 'script'; trusted-types goog#html default";
    let mut page = navigate(RuntimeConfig::chromium_macos(), "https://mail.google.com/", &[
        ("https://mail.google.com/", "text/html", &[("content-security-policy", csp)], "<!doctype html><body><div id=d></div></body>"),
    ]);
    let refused = eval(&mut page, r#"
        window.err = f => { try { f(); return 'ok'; } catch (e) { return e.name; } };
        window.s = document.createElement('script');
        [err(() => d.innerHTML = '<b>x</b>'), err(() => s.text = 'window.ran = 1'), err(() => s.src = 'https://x.test/a.js'),
         err(() => s.setAttribute('src', 'https://x.test/a.js')), err(() => document.write('<p>')), err(() => setTimeout('1')),
         err(() => trustedTypes.createPolicy('other', {}))].join()
    "#);
    assert_eq!(refused, "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,TypeError", "raw strings refused before a default policy");
    let allowed = eval(&mut page, r#"
        const p = trustedTypes.createPolicy('goog#html', { createHTML: s => s });
        d.innerHTML = p.createHTML('<i>ok</i>');
        [d.innerHTML, err(() => trustedTypes.createPolicy('goog#html', {}))].join()
    "#);
    assert_eq!(allowed, "<i>ok</i>,TypeError", "a TrustedHTML passes; duplicate names are refused under CSP");
    let routed = eval(&mut page, r#"
        trustedTypes.createPolicy('default', {
            createHTML: (s, type, sink) => s === 'drop' ? null : s + '<!--' + type + '|' + sink + '-->',
            createScript: s => s,
            createScriptURL: s => s + '?tt',
        });
        d.innerHTML = '<b>x</b>';
        s.text = 'window.ran = 1';
        s.src = 'https://x.test/a.js';
        [d.innerHTML, s.text, s.getAttribute('src'), trustedTypes.defaultPolicy.name,
         err(() => document.write('drop')), err(() => trustedTypes.createPolicy('default', {}))].join('|')
    "#);
    assert_eq!(routed, "<b>x</b><!--TrustedHTML|Element innerHTML-->|window.ran = 1|https://x.test/a.js?tt|default|TypeError|TypeError",
        "raw strings route through the default policy; a null answer refuses the sink");
}
