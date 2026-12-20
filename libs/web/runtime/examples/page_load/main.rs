//! Navigation timings from the native engine, including the browser's download handoff.
//! Run with `h2`, `h3` or `silent` for the latency-injected loopback page. Only
//! contact a remote site when explicitly given its URL on the command line.
//! `outgoing` queues a compute-heavy timer on the outgoing page just before revisiting it.
//! `sniff` omits both the HTTP charset and the HTML encoding declaration.
//! `cache` measures contention on a fresh temporary profile without any sockets.
//! `bulk-h2` and `bulk-h3` time three buffered and three pulled 4 MiB responses on a warm connection.
//! `records` isolates the cost of authenticating and opening 4 MiB of records.
//! `bindings` measures first access to Web APIs in a document and its child.
#![forbid(unsafe_code)]

mod cache;
mod peer;
// The same codec as the wire inspector, without making HPACK public API.
#[path = "../../../net/src"]
mod codec {
    pub(super) mod hpack;
}
use makepad_web_net::NetError;
use makepad_web_runtime::{DevToolsNetState, PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn main() {
    for arg in std::env::args().skip(1) {
        if arg == "cache" { cache::measure(); continue; }
        if arg == "bindings" { bindings(); continue; }
        if arg == "records" { peer::records(); continue; }
        if matches!(arg.as_str(), "bulk-h2" | "bulk-h3") {
            peer::Server::start(&arg[5..]).bulk(&arg[5..]);
            continue;
        }
        let (wake, ready) = mpsc::sync_channel(1);
        let config = RuntimeConfig {
            wake: Some(Arc::new(move || { let _ = wake.try_send(Instant::now()); })),
            download_sink: Some(Arc::new(|_, _| false)),
            ..Default::default()
        };
        let size = Size::new(1024., 768.);
        let server = matches!(arg.as_str(), "h2" | "h3" | "silent" | "sniff" | "outgoing").then(|| peer::Server::start(&arg));
        let (url, mut page) = match &server {
            Some(peer) => (peer.url(), PageSession::with_transport(size, config, peer.transport())),
            None => (arg.clone(), PageSession::new(size, config)),
        };
        page.devtools_set_network_open(false);
        for run in ["cold", "warm"] {
            println!("{} {run}", makepad_web_net::diag::sanitize_url_str(&arg));
            if arg == "outgoing" && run == "warm" {
                let cmd = PageCommand::EvalJs { id: 1, source: "setTimeout(() => {
                    let sum = 0;
                    for (let i=0; i<12000000; ++i) sum += Math.sqrt(i);
                    window.sum = sum;
                }, 0)".into() };
                let result = page.handle_command(cmd, &mut FixedTextMeasurer);
                assert!(result.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, .. }))));
                assert_eq!(page.next_wakeup(), Some(Duration::ZERO));
            }
            let start = Instant::now();
            measure(&mut page, &url, &ready);
            if let Some(peer) = &server {
                peer.report(start);
                let stats = page.stats();
                assert_eq!((stats.stylesheets_loaded, stats.scripts_executed, stats.images_loaded), (2, 4, 12));
                assert_eq!(stats.js_errors, 0);
            }
        }
    }
}

/// Measure feature discovery without a server or a real site's scripts.
/// Install the same interfaces in two fresh windows, then use their methods.
fn bindings() {
    let mut page = PageSession::with_transport(Size::new(1024., 768.), RuntimeConfig::default(), makepad_web_net::MockTransport::default());
    let start = Instant::now();
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.test/".into(), html: "<!doctype html><body><iframe></iframe>".into(),
    }, &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(1));
    let setup = start.elapsed();
    let mut eval = |source: &str| {
        let cmd = PageCommand::EvalJs { id: 1, source: source.into() };
        let start = Instant::now();
        let reply = page.handle_command(cmd, &mut FixedTextMeasurer);
        let elapsed = start.elapsed();
        let result = reply.into_iter().find_map(|event| match event {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
            _ => None,
        });
        assert_eq!(result, Some((true, "true".into())));
        elapsed.as_micros()
    };
    let discover = "(() => {
        for (const w of [window, document.querySelector('iframe').contentWindow]) {
            for (const name of ['CSSStyleValue','DOMPointReadOnly','XPathResult','Observable','VTTCue'])
                if (typeof w[name] !== 'function') throw Error(name);
        }
        return true;
    })()";
    let first = eval(discover);
    let warm = eval(discover);
    let methods = eval("new DOMPoint(3,4).matrixTransform().y === 4 && CSS.px(3).add(CSS.px(2)).to('px').value === 5");
    println!("bindings setup_us={} first_us={first} warm_us={warm} use_us={methods}", setup.as_micros());
}

fn measure(page: &mut PageSession, url: &str, ready: &mpsc::Receiver<Instant>) {
    page.devtools_start_perf_recording();
    let start = Instant::now();
    let mut events = page.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
    let mut first_frame = None;
    let mut turns = 0;
    let mut delays = Vec::new();
    loop {
        if events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))) {
            first_frame.get_or_insert_with(|| start.elapsed().as_micros());
        }
        let left = Duration::from_secs(30).saturating_sub(start.elapsed());
        if !page.is_loading() || left.is_zero() { break; }
        let wait = page.next_wakeup().unwrap_or(left).min(left);
        if let Ok(woken) = ready.recv_timeout(wait) { delays.push(woken.elapsed().as_micros()); }
        events = page.poll(&mut FixedTextMeasurer);
        turns += 1;
    }
    let wall = start.elapsed().as_micros();
    let trace = page.devtools_stop_perf_recording();
    delays.sort_unstable();
    println!("wake_to_poll_us={delays:?}");
    let (mut parse, mut js, mut style, mut layout, mut paint) = (0, 0, 0, 0, 0);
    for f in &trace.frames {
        let p = f.phases;
        parse += p.html_parse_us;
        js += p.js_exec_us + p.js_microtasks_us;
        style += p.style_engine_us + p.style_recalc_us;
        layout += p.layout_total_us;
        paint += p.paint_build_us;
    }
    let entries = page.devtools_network_entries();
    let failures = entries.iter().filter(|e| e.state != DevToolsNetState::Finished).count();
    println!("wall_us={wall} frame_us={first_frame:?} turns={turns} done={} requests={} failures={failures} stats={:?}",
        !page.is_loading(), entries.len(), page.stats());
    println!("parse_us={parse} js_us={js} style_us={style} layout_us={layout} paint_us={paint}");
    for e in entries {
        let t = e.timing;
        if let Some(reason) = &e.error {
            let category = reason.split([' ', '(', ':']).next().unwrap_or_default();
            println!("failed={} kind={category:?}", makepad_web_net::diag::sanitize_url_str(&e.url));
        }
        println!("{:?} {:?} {:?} {:?} start_ms={:.2} duration_ms={:.2} dns_us={} tcp_us={} tls_us={} ttfb_us={} download_us={} bytes={} conn={} reused={} redirects={}",
            e.category, e.status, e.state, e.protocol, e.start_offset_ms, e.duration_ms,
            t.dns_us, t.tcp_us, t.tls_us, t.ttfb_us, t.download_us, t.transfer_bytes, t.conn_id, t.connection_reused, e.redirect_count);
    }
}
