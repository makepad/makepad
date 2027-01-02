//! Navigation timings from the native engine, including the browser's download handoff.
//! Run with `h2`, `h3` or `silent` for the latency-injected loopback page. Only
//! contact a remote site when explicitly given its URL on the command line.
//! `outgoing` queues a compute-heavy timer on the outgoing page just before revisiting it.
//! `sniff` omits both the HTTP charset and the HTML encoding declaration.
//! `cache` measures contention on a fresh temporary profile without any sockets.
//! `bulk-h2` and `bulk-h3` time three buffered and three pulled 4 MiB responses on a warm connection.
//! `records` isolates the cost of authenticating and opening 4 MiB of records.
//! `bindings` measures first access to Web APIs in a document and its child.
//! `shape` measures the pages after it with the bundled fonts, their CJK and emoji faces opened on
//! demand and every installed family answered as missing a turn after it was asked for.
//! `shape-slow` does so on a machine that takes 2.4 s to open one of the two.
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
use makepad_web_paint::shaper_catalog::OnDemandFace;
use makepad_web_paint::{FallbackOrder, FontFaceBytes, ShaperCatalog, SiteTextMeasurer};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size, TextMeasurer};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Roughly what the CJK and the emoji face draw that the bundled faces do not.
fn ideograph(ch: char) -> bool {
    matches!(ch as u32, 0x0180..=0x04ff | 0x1d00..=0x1dbf | 0x1e00..=0x27ff | 0x2900..=0xabff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xfe10..=0xffef | 0x20000..=0x323af)
}
fn pictograph(ch: char) -> bool { matches!(ch as u32, 0x203c..=0x3299 | 0x1f000..=0x1faff) }

/// The bundled faces from this checkout, opened as the browser opens them.
fn bundled_fonts(opening: Duration) -> Arc<ShaperCatalog> {
    let face = |file: &str| {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../widgets/resources").join(file);
        Some(FontFaceBytes { data: std::fs::read(path).ok()?.into(), face_index: 0, weight: 400, italic: false, family_lower: "bundled".into() })
    };
    let bundled = ["IBMPlexSans-Text.ttf", "IBMPlexSans-SemiBold.ttf", "IBMPlexSans-Italic.ttf", "IBMPlexSans-BoldItalic.ttf",
        "LiberationMono-Regular.ttf"].map(|file| face(file).expect("a bundled font"));
    let catalog = ShaperCatalog::new(bundled, FallbackOrder::BundledFirst);
    catalog.set_on_demand_fallbacks([("LXGWWenKaiRegular.ttf", false, ideograph as fn(char) -> bool), ("NotoColorEmoji.ttf", true, pictograph)]
        .map(|(file, color, draws)| OnDemandFace::new(color, draws, Box::new(move || { std::thread::sleep(opening); face(file) }))).into());
    catalog
}

fn main() {
    let mut fonts = None;
    for arg in std::env::args().skip(1) {
        if arg == "shape" { fonts = Some(bundled_fonts(Duration::ZERO)); continue; }
        if arg == "shape-slow" { fonts = Some(bundled_fonts(Duration::from_millis(2400))); continue; }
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
            // As the browser opens a page: its script engine is made on the page's time.
            None => (arg.clone(), PageSession::with_realm_on_demand(size, config)),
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
            measure(&mut page, &url, &ready, fonts.as_ref());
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

fn measure(page: &mut PageSession, url: &str, ready: &mpsc::Receiver<Instant>, fonts: Option<&Arc<ShaperCatalog>>) {
    let mut measurer: Box<dyn TextMeasurer> = match fonts {
        Some(catalog) => Box::new(SiteTextMeasurer::new(catalog.clone())),
        None => Box::new(FixedTextMeasurer),
    };
    let font_wait = fonts.map(|catalog| catalog.fallback_wait());
    let mut missing_families = 0;
    page.devtools_start_perf_recording();
    let start = Instant::now();
    let mut events = page.handle_command(PageCommand::Navigate { url: url.into() }, &mut *measurer);
    let mut first_frame = None;
    let mut turns = 0;
    let mut delays = Vec::new();
    let mut slow = Vec::new();
    let mut display = start;
    loop {
        if events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))) {
            first_frame.get_or_insert_with(|| start.elapsed().as_micros());
        }
        let left = Duration::from_secs(30).saturating_sub(start.elapsed());
        if !page.is_loading() || left.is_zero() { break; }
        // A visible page gets its animation frames from a 60 Hz display.
        let raf = page.has_pending_raf();
        let frame = if raf { (display + Duration::from_micros(16_667)).saturating_duration_since(Instant::now()) } else { left };
        let wait = page.next_wakeup().unwrap_or(left).min(left).min(frame);
        if let Ok(woken) = ready.recv_timeout(wait) { delays.push(woken.elapsed().as_micros()); }
        for ask in fonts.iter().flat_map(|catalog| catalog.pending_lookups()) {
            missing_families += u32::from(fonts.is_some_and(|catalog| catalog.settle_system_family(&ask, Vec::new())));
        }
        let turn = Instant::now();
        let raf = raf && turn - display >= Duration::from_micros(16_667);
        if raf { display = turn; }
        events = page.tick(raf, &mut *measurer);
        turns += 1;
        if turn.elapsed() >= Duration::from_millis(20) { slow.push(((turn - start).as_millis(), turn.elapsed().as_millis())); }
    }
    let wall = start.elapsed().as_micros();
    let trace = page.devtools_stop_perf_recording();
    delays.sort_unstable();
    if let Some((catalog, before)) = fonts.zip(font_wait) {
        println!("font_wait_us={} missing_families={missing_families}", (catalog.fallback_wait() - before).as_micros());
    }
    println!("wake_to_poll_us={delays:?}");
    println!("slow_turns_at_ms={slow:?}");
    let (mut parse, mut js, mut style, mut layout, mut paint) = (0, 0, 0, 0, 0);
    for f in &trace.frames {
        let p = f.phases;
        if p.total_engine_us() >= 5_000 {
            println!("turn at_ms={:.0} engine_us={} parse={} js={} style_engine={} style={} layout={} (build={} bfc={} flex={} grid={} ifc={} table={}) paint={} passes={} forced={} styled={} nodes={} boxes={}",
                f.timestamp_ms, p.total_engine_us(), p.html_parse_us, p.js_exec_us + p.js_timers_us + p.js_microtasks_us, p.style_engine_us, p.style_recalc_us,
                p.layout_total_us, p.layout_build_us, p.layout_bfc_us, p.layout_flex_us, p.layout_grid_us, p.layout_ifc_us, p.layout_table_us,
                p.paint_build_us, f.layout_passes, f.forced_sync_layouts, f.style_dirty_count, f.dom_nodes, f.layout_boxes);
        }
        parse += p.html_parse_us;
        js += p.js_exec_us + p.js_microtasks_us;
        style += p.style_engine_us + p.style_recalc_us;
        layout += p.layout_total_us;
        paint += p.paint_build_us;
    }
    let entries = page.devtools_network_entries();
    let failures = entries.iter().filter(|e| e.state != DevToolsNetState::Finished).count();
    if let Some(peak) = std::fs::read_to_string("/proc/self/status").ok().as_deref()
        .and_then(|status| status.lines().find_map(|line| line.strip_prefix("VmHWM:"))) { println!("peak_rss={}", peak.trim()); }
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
