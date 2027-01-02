#![forbid(unsafe_code)]

use super::*;
use wt::{PageCommand, PageEvent, TextMeasurer, WebInputEvent};

const WAIT: Duration = Duration::from_secs(5);
const VIEW: wt::Size = wt::Size::new(240., 140.);

struct TestSite {
    transport: ThreadSiteTransport,
    signal: mpsc::Receiver<()>,
}

impl TestSite {
    fn new(name: &str, measurer: Box<dyn SiteTextMeasurerOps>) -> Self {
        Self::with_release(name, measurer, None, Duration::from_secs(20))
    }

    fn with_release(name: &str, measurer: Box<dyn SiteTextMeasurerOps>, release_heap: Option<fn()>, heap_trim_interval: Duration) -> Self {
        let (wake, signal) = mpsc::sync_channel(1);
        let config = SiteTransportConfig {
            site_key: SiteKey(name.into()), unresponsive_threshold: Duration::from_millis(25),
            services: BrowserServicesHandle::from_config(crate::RuntimeConfig {
                script_ops_budget: u64::MAX, turn_ops_budget: u64::MAX, fetch_workers: 1, ..Default::default()
            }),
            ui_wake: Some(Arc::new(move || { let _ = wake.try_send(()); })),
            release_heap, heap_trim_interval,
            ..Default::default()
        };
        let transport = ThreadSiteTransport::spawn(config, measurer).unwrap();
        let site = Self { transport, signal };
        site.send(SiteCommand::OpenTab { tab_id: 1, url: "about:blank".into(), viewport: VIEW, dpi: 1., dark: false, network_tools_open: false });
        site.load("<p>ready</p>");
        site.query(SiteQuery::A11yPageState).unwrap();
        while site.transport.try_recv().is_some() {}
        site
    }

    fn fixed(name: &str) -> Self { Self::new(name, Box::new(wt::FixedTextMeasurer)) }
    fn send(&self, cmd: SiteCommand) { self.transport.send(cmd).unwrap(); }
    fn page(&self, cmd: PageCommand) { self.send(SiteCommand::Page { tab_id: 1, cmd }); }
    fn load(&self, html: &str) { self.page(load(html)); }
    fn eval(&self, source: &str) { self.page(eval(source)); }
    fn query(&self, query: SiteQuery) -> Result<SiteReply, SiteError> { self.transport.query_sync(1, query, WAIT) }

    fn until(&self, mut accept: impl FnMut(&SiteEvent) -> bool) -> SiteEvent {
        let deadline = Instant::now() + WAIT;
        loop {
            while let Some(event) = self.transport.try_recv() {
                if accept(&event) { return event; }
                assert!(!matches!(event, SiteEvent::Crashed { .. }), "unexpected crash: {event:?}");
            }
            self.signal.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("site event before deadline");
        }
    }

    fn unresponsive(&self) {
        self.until(|event| matches!(event, SiteEvent::Unresponsive { tab_id: 1, elapsed_ms } if *elapsed_ms >= 25));
    }
}

fn load(html: &str) -> PageCommand {
    PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }
}

fn eval(source: &str) -> PageCommand {
    PageCommand::EvalJs { id: 1, source: source.into() }
}

#[test]
fn frozen_page_deadlines_wait_for_the_control_clock() {
    let m = &mut wt::FixedTextMeasurer;
    let mut page = PageSession::new(VIEW, crate::RuntimeConfig { deterministic_clock: true, ..Default::default() });
    page.handle_command(load(r#"<script>
        var ticks = [];
        setTimeout(() => ticks.push(performance.now()), 10);
        requestAnimationFrame(t => ticks.push(t));
    </script>"#), m);
    page.advance_time(Duration::from_millis(9), true, m);
    assert_eq!(js(&mut page, "ticks.join(',')"), "9");
    assert_eq!(page.next_wakeup(), None);
    page.advance_time(Duration::from_millis(1), true, m);
    assert_eq!(js(&mut page, "ticks.join(',')"), "9,10");
}

#[test]
fn visible_site_samples_the_animation_timeline_once_per_display_frame() {
    let site = TestSite::fixed("timeline");
    site.load("<script>function animate(t) { window.frameTime = t; requestAnimationFrame(animate) } requestAnimationFrame(animate)</script>");
    let check = |source: &str| {
        site.eval(source);
        let result = site.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { .. }, .. }));
        assert!(matches!(&result, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, value, .. }, .. }
            if value == "true"), "{source}: {result:?}");
    };
    site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 1 });
    check("window.sample = document.timeline.currentTime; window.start = performance.now(); frameTime === sample");
    // `performance.now()` is coarsened, so two evals can read one tick: wait for it to move.
    check("while (performance.now() - start < 2) {} document.timeline.currentTime === sample");
    site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 2, vsync_ns: 2 });
    check("document.timeline.currentTime > sample && frameTime === document.timeline.currentTime");
    site.send(SiteCommand::SetVisible { tab_id: 1, visible: false });
    check("window.hiddenSample = document.timeline.currentTime; true");
    check("const hidden = performance.now(); while (performance.now() - hidden < 2) {} document.timeline.currentTime > hiddenSample");
}

#[test]
fn w2int_site_wakes_at_animation_boundaries_and_for_script() {
    let sink = TestSite::fixed("animation-demand");
    let mut tab = TabState::new(PageSession::new(VIEW, crate::RuntimeConfig::default()));
    let m = &mut wt::FixedTextMeasurer;
    let events = tab.session.handle_command(load(r#"<!doctype html><style>
        @keyframes fade { from { opacity:.25 } to { opacity:.75 } }
        div { width:80px; height:40px; background:red; animation:fade 60s linear 30s 2 both }
        </style><div></div><script>
        var log = [];
        for (const k of ['animationstart','animationiteration','animationend'])
            document.addEventListener(k, e => log.push(e.type));
        </script>"#), m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    assert_eq!(tab.last_frame.as_ref().unwrap().display_list.compositor_anims.len(), 1);
    let events = tab.session.advance_time(Duration::ZERO, true, m);
    tab.publish(2, events, true, m, &sink.transport.shared);
    for (limit, expected) in [(30, "animationstart"), (60, "animationiteration"), (60, "animationend")] {
        assert!(matches!(tab.last_render, Some((false, Some(_)))) && tab.deadline.is_some());
        let due = tab.session.next_wakeup().unwrap();
        assert!(due > Duration::from_secs(limit - 1) && due <= Duration::from_secs(limit) + Duration::from_nanos(1));
        let events = tab.session.advance_time(due, false, m);
        tab.publish(2, events, false, m, &sink.transport.shared);
        assert_eq!(js(&mut tab.session, "log.splice(0).join(',')"), expected);
    }
    assert_eq!(tab.last_render, Some((false, None)));
    assert!(tab.last_frame.as_ref().unwrap().display_list.compositor_anims.is_empty());

    let events = tab.session.handle_command(eval(r#"
        var a = document.querySelector('div').animate([{opacity:1},{opacity:.2}], {duration:1000,iterations:30});
        a.finished.then(() => log.push('finished'));
        requestAnimationFrame(() => log.push('frame'));
    "#), m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    assert_eq!(tab.last_render, Some((true, None)));
    let events = tab.session.advance_time(Duration::ZERO, true, m);
    tab.publish(2, events, true, m, &sink.transport.shared);
    let frame = tab.last_frame.as_ref().unwrap();
    assert_eq!(frame.display_list.compositor_anims.len(), 1, "promote even at opacity one");
    assert_eq!(tab.last_render, Some((false, Some(30_000))));
    assert_eq!(js(&mut tab.session, "log.join(',')"), "frame");
    assert!(!tab.session.has_pending_raf());
    let due = tab.session.next_wakeup().unwrap();
    assert_eq!(due, Duration::from_secs(30));
    let events = tab.session.advance_time(due, false, m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    assert_eq!(js(&mut tab.session, "log.join(',')"), "frame,finished");
    assert_eq!(tab.last_render, Some((false, None)));
}

#[test]
fn committed_fades_share_their_base_and_replay_after_a_skipped_frame() {
    let sink = TestSite::fixed("opacity");
    let mut tab = TabState::new(PageSession::new(VIEW, crate::RuntimeConfig::default()));
    let m = &mut wt::FixedTextMeasurer;
    let events = tab.session.handle_command(load("<style>body{margin:0;height:1000px}div{opacity:.2;height:20px;background:red}</style>
        <div></div><div></div>"), m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    let frame = || {
        let SiteEvent::Frame(f) = sink.until(|e| matches!(e, SiteEvent::Frame(f) if f.tab_id == 2)) else { unreachable!() };
        f
    };
    let base = frame();
    let window = tab.session.host.paint_cache.windowed().unwrap();
    let slots: Vec<_> = (0..tab.session.paint_tree().nodes.len())
        .filter_map(|n| Some((n, window.opacity_slot(n)?))).collect();
    assert_eq!(slots.len(), 2);
    for (step, (i, opacity)) in [(0, 0.4), (1, 0.7), (0, 0.2)].into_iter().enumerate() {
        let host = &mut tab.session.host;
        assert!(host.paint_cache.queue_opacity(slots[i].0, opacity));
        host.dirty.paint = true;
        let mut events = Vec::new();
        tab.session.flush(m, &mut events);
        assert!(!events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))));
        tab.publish(2, events, false, m, &sink.transport.shared);
        let update = frame();
        assert!(Arc::ptr_eq(&base.display_list, &update.display_list));
        assert_eq!(update.frame_rev, base.frame_rev + 1 + step as u64);
        assert_eq!(update.opacity.len(), (step + 1).min(2));
        let mut replayed = (*base.display_list).clone();
        for &(index, value) in &update.opacity { replayed.items[index] = wt::DisplayItem::PushOpacity(value); }
        assert_eq!(Some(&replayed), tab.session.display_list());
    }
    let host = &mut tab.session.host;
    assert!(host.paint_cache.queue_opacity(slots[0].0, 0.6));
    host.paint_tree.viewport_scroll.y = 0.25;
    host.dirty.paint = true;
    let mut events = Vec::new();
    tab.session.flush(m, &mut events);
    tab.publish(2, events, false, m, &sink.transport.shared);
    let scrolled = frame();
    assert!(!Arc::ptr_eq(&base.display_list, &scrolled.display_list));
    assert!(scrolled.opacity.is_empty());
    assert_eq!(Some(scrolled.display_list.as_ref()), tab.session.display_list());
}

#[test]
fn page_session_abort_handle_stops_infinite_js_loop() {
    let (arm, handle) = mpsc::channel();
    let (done, result) = mpsc::channel();
    let thread = thread::Builder::new().stack_size(8 << 20).spawn(move || {
        let mut s = PageSession::new(VIEW, crate::RuntimeConfig { script_ops_budget: u64::MAX, ..Default::default() });
        let before = s.abort_handle();
        s.handle_command(load("<p>new realm</p>"), &mut wt::FixedTextMeasurer);
        assert!(Arc::ptr_eq(&before, &s.abort_handle()), "the handle survives a document replacement");
        // Warm eval + BudgetExceeded + settle paths before timing the abort latency.
        s.handle_command(eval("1+1"), &mut wt::FixedTextMeasurer);
        s.config.script_ops_budget = 1;
        s.handle_command(eval("while(true){}"), &mut wt::FixedTextMeasurer);
        s.config.script_ops_budget = u64::MAX;
        // Signal from inside eval, after parsing and compiling the script, before its loop.
        s.js.as_mut().unwrap().set_clock_hook(Some(Box::new(move || {
            let _ = arm.send(before.clone());
            0.
        })));
        let _ = done.send(s.handle_command(eval("Date.now(); while(true){}"), &mut wt::FixedTextMeasurer));
    }).unwrap();
    let flag = handle.recv_timeout(WAIT).unwrap();
    assert!(matches!(result.recv_timeout(Duration::from_millis(20)), Err(mpsc::RecvTimeoutError::Timeout)));
    let abort_start = Instant::now();
    flag.store(true, Ordering::Release);
    let events = result.recv_timeout(Duration::from_millis(100))
        .unwrap_or_else(|e| panic!("VM responded to abort after {:?}: {e:?}", abort_start.elapsed()));
    assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. })
        if value.contains("Script aborted"))), "the interrupted script returned its termination error");
    thread.join().unwrap();
}

/// The site-wide JIT switch reaches every open tab at once and each tab opened after it; off,
/// every tab's backends go.
#[test]
fn site_jit_switch_reaches_open_and_later_tabs() {
    let site = TestSite::fixed("jit");
    let stats = |tab: u64| match site.transport.query_sync(tab, SiteQuery::JitStats, WAIT) {
        Ok(SiteReply::JitStats(s)) => (s.enabled, s.js_backend_active, s.wasm_backend_active),
        other => panic!("tab {tab}: {other:?}"),
    };
    let (js, wasm) = (crate::JIT_SUPPORTED, crate::JIT_SUPPORTED && cfg!(feature = "wasm"));
    assert_eq!(stats(1), (false, false, false), "off by default");
    site.send(SiteCommand::SetJitEnabled(true));
    assert_eq!(stats(1), (true, js, wasm), "the open tab switches at once");
    site.send(SiteCommand::OpenTab { tab_id: 2, url: "about:blank".into(), viewport: VIEW, dpi: 1., dark: false, network_tools_open: false });
    assert_eq!(stats(2), (true, js, wasm), "a tab opened later starts with it");
    site.send(SiteCommand::SetJitEnabled(false));
    assert_eq!((stats(1), stats(2)), ((false, false, false), (false, false, false)), "off, both drop it");
}

#[test]
fn site_thread_keeps_ui_unblocked_during_heavy_js_turn() {
    let a = TestSite::fixed("busy");
    let b = TestSite::fixed("interactive");
    b.load("<body style='height:1500px'>Äpfel ÄPFEL");
    // Warm up fragment navigation + wheel scroll once before timing concurrent turn latency.
    b.page(PageCommand::Navigate { url: "https://example.test/#top".into() });
    b.page(PageCommand::Input(WebInputEvent::Wheel { x: 10., y: 10., dx: 0., dy: 10. }));
    b.until(|e| matches!(e, SiteEvent::Frame(f) if f.scroll_offset.y > 0.));
    b.query(SiteQuery::A11yPageState).unwrap();
    a.eval("let until = Date.now() + 250; while (Date.now() < until) {}");
    a.unresponsive();
    let start = Instant::now();
    b.page(PageCommand::Navigate { url: "https://example.test/#top".into() });
    b.page(PageCommand::Input(WebInputEvent::Wheel { x: 10., y: 10., dx: 0., dy: 40. }));
    b.until(|e| matches!(e, SiteEvent::Frame(f) if f.scroll_offset.y > 0.));
    assert!(start.elapsed() < Duration::from_millis(25), "independent site's navigation and scroll took {:?}", start.elapsed());
    assert!(matches!(b.query(SiteQuery::FindInPage { query: "äpfel".into() }).unwrap(),
        SiteReply::FindInPage(rects) if rects.len() == 2 && rects[1].x > rects[0].x));
    assert_ne!(a.transport.shared.turn_started_ns.load(Ordering::Acquire), 0, "busy turn still in flight");
    a.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, .. }, .. }));
}

#[derive(Default)]
struct TestMeasurer {
    panic_on_measure: Arc<AtomicBool>,
    last_font: Option<(String, u16, u16, bool, Arc<[u8]>)>,
}

impl TextMeasurer for TestMeasurer {
    fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics { wt::FixedTextMeasurer.font_metrics(font) }
    fn measure_width(&mut self, font: &wt::FontSpec, text: &str) -> f32 {
        assert!(!self.panic_on_measure.load(Ordering::Acquire), "injected measurement panic");
        wt::FixedTextMeasurer.measure_width(font, text)
    }
}

impl SiteTextMeasurerOps for TestMeasurer {
    fn put_web_font(&mut self, family: String, weight: u16, italic: bool, data: Arc<[u8]>) {
        self.put_web_font_with_range(family, weight, weight, italic, data);
    }
    fn put_web_font_with_range(&mut self, family: String, min: u16, max: u16, italic: bool, data: Arc<[u8]>) {
        self.last_font = Some((family, min, max, italic, data));
    }
    fn clear_web_fonts(&mut self) { self.last_font = None; }
}

#[test]
fn first_script_geometry_read_uses_the_sites_live_font_metrics() {
    struct Wide;
    impl TextMeasurer for Wide {
        fn font_metrics(&mut self, font: &wt::FontSpec) -> wt::FontMetrics { wt::FixedTextMeasurer.font_metrics(font) }
        fn measure_width(&mut self, _: &wt::FontSpec, text: &str) -> f32 { 23. * text.len() as f32 }
    }
    impl SiteTextMeasurerOps for Wide {
        fn put_web_font(&mut self, _: String, _: u16, _: bool, _: Arc<[u8]>) {}
        fn clear_web_fonts(&mut self) {}
    }
    let site = TestSite::new("measure", Box::new(Wide));
    for _ in 0..2 {
        site.load("<!doctype html><span id=label style='display:inline-block;font:10px sans-serif'>a</span>");
        for script in ["label.textContent='abcd';label.offsetWidth", "label.offsetWidth"] {
            site.eval(script);
            let result = site.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { .. }, .. }));
            assert!(matches!(&result, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, value, .. }, .. }
                if value == "92"), "{result:?}");
        }
    }
}

#[test]
fn site_thread_panic_is_contained_to_single_site() {
    let armed = Arc::new(AtomicBool::new(false));
    let bad = TestSite::new("recover", Box::new(TestMeasurer { panic_on_measure: armed.clone(), ..Default::default() }));
    let good = TestSite::fixed("unaffected");
    armed.store(true, Ordering::Release);
    let reply = bad.query(SiteQuery::FindInPage { query: "ready".into() });
    assert!(matches!(reply, Err(SiteError::Crashed(reason)) if reason.contains("injected measurement panic")));
    bad.until(|event| matches!(event, SiteEvent::Crashed { tab_id: 1, reason } if reason.contains("injected measurement panic")));
    assert!(!bad.transport.is_alive());
    assert!(bad.transport.shared.inbox.lock().unwrap().pending_queries.is_empty());
    assert!(good.query(SiteQuery::A11yPageState).is_ok());
    drop(bad);
    let fresh = TestSite::fixed("recover");
    assert!(fresh.query(SiteQuery::DomSnapshot { max_nodes: 10 }).is_ok());
}

#[test]
fn a_page_that_was_busy_says_so_when_its_turn_ends() {
    let site = TestSite::fixed("busy");
    site.eval("for (const end = Date.now() + 100; Date.now() < end;);");
    site.unresponsive();
    site.until(|event| matches!(event, SiteEvent::Responsive { tab_id: 1 }));
}

#[test]
fn site_thread_watchdog_aborts_infinite_loop() {
    let a = TestSite::fixed("watchdog");
    a.eval("1+1");
    a.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, .. }, .. }));
    a.eval("while(true){}");
    a.unresponsive();
    assert!(a.transport.is_alive(), "the warning leaves Wait and Kill available");
    assert!(matches!(a.transport.query_sync(1, SiteQuery::InspectedNode, Duration::from_millis(25)), Err(SiteError::Timeout)));
    while let Some(event) = a.transport.try_recv() {
        assert!(!matches!(event, SiteEvent::Unresponsive { .. }), "one warning per stuck turn");
    }
    let start = Instant::now();
    a.send(SiteCommand::Terminate);
    assert!(!a.transport.is_alive());
    drop(a);
    assert!(start.elapsed() < Duration::from_millis(100), "abort and join took {:?}", start.elapsed());
    // Detached, a transport keeps no thread to wait for: dropping it never joins.
    let mut b = TestSite::fixed("watchdog-detached");
    b.transport.terminate_detached();
    assert!(!b.transport.is_alive() && b.transport.worker.is_none() && b.transport.watchdog.is_none());
}

#[test]
fn site_query_times_out_cleanly_when_site_is_busy() {
    let a = TestSite::fixed("query");
    a.eval("while(true){}");
    a.unresponsive();
    let timed = a.transport.query_sync(1, SiteQuery::DomSnapshot { max_nodes: 10 }, Duration::from_millis(20));
    assert!(matches!(timed, Err(SiteError::Timeout)));
    let (flag, req_id) = {
        let inbox = a.transport.shared.inbox.lock().unwrap();
        assert!(inbox.pending_queries.is_empty(), "the timed out caller released its sender");
        (inbox.aborts[&1].clone(), inbox.next_id)
    };
    a.send(SiteCommand::Query { req_id, tab_id: 1, query: SiteQuery::InspectedNode });
    flag.store(true, Ordering::Release);
    a.until(|e| {
        if let SiteEvent::QueryReply { req_id: id, reply } = e {
            assert!(matches!(reply, SiteReply::InspectedNode(None)), "timed out query leaked onto uplink");
            return *id == req_id;
        }
        false
    });
    assert!(matches!(a.transport.query_sync(99, SiteQuery::InspectedNode, WAIT), Err(SiteError::TabNotFound(99))));
}

#[test]
fn resource_ops_always_precede_committed_frame() {
    let a = TestSite::fixed("resources");
    a.load(concat!("<canvas id='c' width='8' height='8'></canvas>",
        "<script>document.getElementById('c').getContext('2d').fillRect(0,0,8,8)</script>",
        "<img src='data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAADCAIAAAA2iEnWAAAAD0lEQVR4nGNgaGAAIRQKAB+VAwEwym9BAAAAAElFTkSuQmCC'>"));
    let mut cleared = false;
    let mut canvases = HashSet::new();
    let mut images = HashSet::new();
    a.until(|event| match event {
        SiteEvent::Resources { tab_id: 1, ops, .. } => {
            for op in ops {
                match op {
                    ResourceOp::Clear => { cleared = true; canvases.clear(); images.clear(); }
                    ResourceOp::PutCanvasRgba { handle, .. } | ResourceOp::PutCanvasGpu { handle, .. } => { canvases.insert(*handle); }
                    ResourceOp::PutImageRgba { handle, .. } | ResourceOp::PutImageEncoded { handle, rgba: Some(_), .. } => { images.insert(*handle); }
                    _ => {}
                }
            }
            false
        }
        SiteEvent::Frame(f) => {
            assert!(cleared, "the new document's clear precedes its first frame");
            let mut saw_canvas = false;
            let mut saw_image = false;
            for item in &f.display_list.items {
                if let wt::DisplayItem::DrawCanvas { canvas, .. } = item {
                    assert!(canvases.contains(canvas), "frame references a canvas before its upload");
                    saw_canvas = true;
                }
                if let wt::DisplayItem::DrawImage { image, .. } = item {
                    assert!(images.contains(image), "frame references an image before its upload");
                    saw_image = true;
                }
            }
            saw_canvas && saw_image
        }
        SiteEvent::Runtime { event: RuntimeEvent::Resource(_) | RuntimeEvent::Page(PageEvent::Frame(_)), .. }
        | SiteEvent::Page { event: PageEvent::Frame(_), .. } => panic!("resource/frame bypassed its dedicated event"),
        _ => false,
    });

    // A turn may append resource events after paint. Exercise that ordering explicitly,
    // with an opaque font payload so this transport check needs no font decoder.
    let mut tab = TabState::new(PageSession::new(VIEW, Default::default()));
    let mut measurer = TestMeasurer::default();
    let mut events = tab.session.handle_command(load("<p style='font-family:Article'>text</p>"), &mut measurer);
    assert!(events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))));
    let handle = FontHandle(7);
    events.push(RuntimeEvent::Resource(ResourceOp::PutFont {
        handle, family: "Article".into(), weight_min: 200, weight_max: 800, italic: true,
        unicode_ranges: Vec::new(), sfnt_bytes: Arc::new(vec![1, 2, 3]),
    }));
    tab.publish(2, events, false, &mut measurer, &a.transport.shared);
    assert_eq!(measurer.last_font, Some(("Article".into(), 200, 800, true, Arc::from([1, 2, 3]))));
    let mut uploaded = false;
    a.until(|event| match event {
        SiteEvent::Resources { tab_id: 2, ops, .. } => {
            uploaded |= ops.iter().any(|op| matches!(op, ResourceOp::PutFont { handle: h, .. } if *h == handle));
            false
        }
        SiteEvent::Frame(f) if f.tab_id == 2 => {
            assert!(uploaded, "the late font op must reach the compositor before its frame");
            true
        }
        _ => false,
    });
}

#[test]
fn site_keys_follow_schemeful_public_suffix_and_opaque_rules() {
    for (url, key) in [
        ("https://A.shop.example.co.uk:8443/path", "https://example.co.uk"),
        ("http://a.example.co.uk./", "http://example.co.uk."),
        ("https://a.b.github.io", "https://b.github.io"),
        ("https://co.uk", "https://co.uk"),
        ("https://localhost", "https://localhost"),
        ("http://192.0.2.7:8080/", "http://192.0.2.7"),
        ("http://[2001:db8::1]/", "http://[2001:db8::1]"),
        ("about:blank", "opaque:about"), ("data:text/plain,ok", "opaque:data"), ("?", "opaque:invalid"),
    ] {
        assert_eq!(SiteKey::from_url(url).0, key, "{url}");
    }
}

#[test]
fn a_site_timer_wakes_the_ui_when_demand_changes() {
    let sink = TestSite::fixed("timer-demand");
    let mut tab = TabState::new(PageSession::new(VIEW, crate::RuntimeConfig::default()));
    let m = &mut wt::FixedTextMeasurer;
    let demand = || std::iter::from_fn(|| sink.transport.try_recv()).filter_map(|event| match event {
        SiteEvent::NeedsRender { tab_id: 2, has_raf, next_wakeup_ms } => Some((has_raf, next_wakeup_ms)),
        _ => None,
    }).collect::<Vec<_>>();
    let events = tab.session.handle_command(load("<script>setTimeout(() => document.title = 'done', 5000)</script>"), m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    let events = tab.session.advance_time(Duration::ZERO, true, m);
    tab.publish(2, events, true, m, &sink.transport.shared);
    assert!(matches!(demand().last(), Some((false, Some(_)))));
    for _ in 0..3 {
        let events = tab.session.advance_time(Duration::from_millis(100), false, m);
        tab.publish(2, events, false, m, &sink.transport.shared);
        assert!(tab.deadline.is_some() && demand().is_empty());
    }
    let events = tab.session.advance_time(Duration::from_secs(5), false, m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    assert_eq!(tab.session.title(), "done");
    assert_eq!(demand(), [(false, None)]);
}

#[test]
fn site_timer_wakes_without_a_compositor_command() {
    let a = TestSite::fixed("timer");
    a.eval("setTimeout(() => { document.title = 'timer fired' }, 15)");
    a.until(|event| matches!(event, SiteEvent::ChromeSnapshot { title, .. } if title == "timer fired"));
    a.eval("requestAnimationFrame(() => { document.title = 'frame fired' })");
    a.until(|event| matches!(event, SiteEvent::NeedsRender { has_raf: true, .. }));
    a.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 17, vsync_ns: 10 });
    a.until(|event| matches!(event, SiteEvent::ChromeSnapshot { title, .. } if title == "frame fired"));
}

fn queued(commands: Vec<SiteCommand>, wire: bool) -> Vec<QueuedRequest> {
    let mut batch = Vec::new();
    for cmd in commands {
        let mut next = QueuedRequest::new(cmd, false, wire).unwrap();
        coalesce_tail(&mut batch, &mut next);
        batch.push(next);
    }
    batch
}

fn check_queues(commands: Vec<SiteCommand>, check: impl Fn(&[SiteCommand])) {
    let mut retry = std::collections::VecDeque::new();
    for cmd in &commands { cmd.clone().queue_for_retry(&mut retry); }
    check(retry.make_contiguous());
    for wire in [false, true] {
        let batch = queued(commands.clone(), wire);
        check(&batch.into_iter().map(|r| r.unpack().unwrap().cmd).collect::<Vec<_>>());
    }
}

#[test]
fn site_busy_wheels_sum_at_the_same_point_and_preserve_observation_order() {
    use SiteCommand::*;
    let wheel = |tab_id, wheel_seq, dy| Wheel { tab_id, nav_epoch: 2, doc_incarnation: 4, wheel_seq,
        dispatch: WheelDispatch::Continue, act: WheelAct::Scroll, prediction: None, x: 23., y: 17., dx: 0.5, dy };
    let mut commands: Vec<_> = (1..=300).map(|seq| wheel(1, seq, 2.)).collect();
    commands.extend([
        wheel(2, 1, 1.), wheel(1, 301, 1.), wheel(1, 302, -7.), wheel(1, 303, -1.),
        RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 5 }, wheel(1, 304, -4.),
        Query { tab_id: 1, req_id: 2, query: SiteQuery::A11yPageState }, wheel(1, 305, -1.),
        Page { tab_id: 1, cmd: PageCommand::Reload }, wheel(1, 306, -3.), wheel(1, 305, -3.),
        Wheel { tab_id: 1, nav_epoch: 2, doc_incarnation: 4, wheel_seq: 307,
            dispatch: WheelDispatch::Continue, act: WheelAct::Scroll, prediction: None, x: 23., y: 200., dx: 0.5, dy: -1. },
    ]);
    check_queues(commands, |batch| assert!(matches!(batch, [
        Wheel { wheel_seq: 300, x: 23., y: 17., dx: 150., dy: 600., .. },
        Wheel { tab_id: 2, .. }, Wheel { wheel_seq: 301, dy: 1., .. }, Wheel { wheel_seq: 303, dy: -8., .. },
        RenderOpportunity { .. }, Wheel { wheel_seq: 304, .. }, Query { .. }, Wheel { wheel_seq: 305, .. },
        Page { .. }, Wheel { wheel_seq: 306, .. }, Wheel { wheel_seq: 305, dy: -3., .. },
        Wheel { wheel_seq: 307, y: 200., dy: -1., .. },
    ]), "{batch:?}"));
}

#[test]
fn wheel_merging_preserves_target_boundaries_even_at_the_same_point() {
    use SiteCommand::Wheel;
    use WheelDispatch::*;
    let wheel = |wheel_seq, dispatch| Wheel { tab_id: 1, nav_epoch: 2, doc_incarnation: 4, wheel_seq, dispatch,
        act: WheelAct::Scroll, prediction: (wheel_seq == 2).then_some((4, wt::Point::new(0., 25.))), x: 10., y: 20., dx: 0., dy: 5. };
    check_queues(vec![wheel(1, Continue), wheel(2, Start), wheel(3, Continue), wheel(4, Chained), wheel(5, Continue)],
        |batch| assert!(matches!(batch, [
            Wheel { wheel_seq: 1, dispatch: Continue, .. }, Wheel { wheel_seq: 3, dispatch: Start, prediction: Some((4, _)), dy: 10., .. },
            Wheel { wheel_seq: 4, dispatch: Chained, .. }, Wheel { wheel_seq: 5, dispatch: Continue, .. },
        ]), "{batch:?}"));
    for (first, next) in [(ContinueSeparate, ContinueProjected), (ChainedSeparate, Chained)] {
        check_queues(vec![wheel(1, next), wheel(2, first), wheel(3, next)], |batch| {
            assert!(matches!(batch, [
                Wheel { wheel_seq: 1, dy: 5., .. },
                Wheel { wheel_seq: 3, dy: 10., dispatch, .. },
            ] if *dispatch == first), "{batch:?}");
        });
    }
}

#[test]
fn a_delayed_wheel_is_acknowledged_without_scrolling_the_new_document() {
    let site = TestSite::fixed("wheel navigation");
    let load = || {
        site.load("<body style='margin:0;height:1200px'><script>
            var calls=0; addEventListener('wheel',()=>calls++,{passive:false})</script>");
        let SiteEvent::Frame(f) = site.until(|e| matches!(e, SiteEvent::Frame(_))) else { unreachable!() };
        (f.nav_epoch, f.doc_incarnation)
    };
    let (old, _) = load();
    let (nav, doc) = load();
    assert_ne!(old, nav);
    let at = |nav_epoch, doc_incarnation, wheel_seq| SiteCommand::Wheel {
        tab_id: 1, nav_epoch, doc_incarnation, wheel_seq, dispatch: WheelDispatch::Continue, act: WheelAct::Scroll, prediction: None, x: 10., y: 20., dx: 0., dy: 80.,
    };
    let wheels = vec![at(old, doc, 1), at(nav, doc + 1, 2), at(nav, doc, 3)];
    check_queues(wheels.clone(), |batch| assert_eq!(batch.len(), 3));
    // The steps of a glide add up while the site is busy, and never into the wheel it was asked about.
    let act = |wheel_seq, act| {
        let mut cmd = at(nav, doc, wheel_seq);
        if let SiteCommand::Wheel { act: a, .. } = &mut cmd { *a = act; }
        cmd
    };
    check_queues(vec![act(1, WheelAct::Ask), act(2, WheelAct::Step), act(3, WheelAct::Step)], |batch| {
        assert!(matches!(batch, [_, SiteCommand::Wheel { act: WheelAct::Step, wheel_seq: 3, dy: 160., .. }]));
    });
    for cmd in wheels {
        site.send(cmd);
    }
    let SiteEvent::Frame(f) = site.until(|e| matches!(e, SiteEvent::Frame(f) if f.ack_wheel_seq == 3)) else { unreachable!() };
    assert_eq!(f.scroll_offset.y, 80.);
    site.eval("calls");
    let result = site.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { .. }, .. }));
    assert!(matches!(result, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, ref value, .. }, .. } if value == "1"));
}

#[test]
fn passive_wheel_cannot_scroll_a_document_opened_by_its_listener() {
    use SiteCommand::*;
    let site = TestSite::fixed("passive replacement");
    site.load("<!doctype html><body style='margin:0;height:1200px'><script>
        addEventListener('wheel',()=>{
            document.open();
            document.write('<!doctype html><body style=margin:0;height:900px>next');
            document.close();
        },{passive:true})</script>");
    let SiteEvent::Frame(first) = site.until(|e| matches!(e, SiteEvent::Frame(_))) else { unreachable!() };
    let (nav_epoch, doc_incarnation) = (first.nav_epoch, first.doc_incarnation);
    site.send(ObserveWheel { tab_id: 1, nav_epoch, doc_incarnation, dispatch: WheelDispatch::Start, x: 20., y: 30., dx: 0., dy: 80. });
    let root = |doc_incarnation, scroll_seq| SyncScroll {
        tab_id: 1, nav_epoch, doc_incarnation, scroll_seq, x: 0., y: 80.,
    };
    let layer = |doc_incarnation, scroll_seq| SyncLayerScrolls {
        tab_id: 1, nav_epoch, doc_incarnation, scroll_seq, root: Some(wt::Point::new(0., 160.)), layers: vec![(3, 0., 20.)],
    };
    site.send(root(doc_incarnation, 1));
    site.send(layer(doc_incarnation, 2));
    let SiteEvent::Frame(next) = site.until(|e| matches!(e, SiteEvent::Frame(f) if f.ack_scroll_seq == 2)) else { unreachable!() };
    assert_eq!(next.nav_epoch, nav_epoch);
    assert_ne!(next.doc_incarnation, doc_incarnation);
    assert_eq!(next.scroll_offset.y, 0.);
    check_queues(vec![root(doc_incarnation, 1), root(next.doc_incarnation, 2),
        layer(doc_incarnation, 3), layer(next.doc_incarnation, 4)], |batch| assert_eq!(batch.len(), 4));
    site.send(layer(next.doc_incarnation, 3));
    let SiteEvent::Frame(moved) = site.until(|e| matches!(e, SiteEvent::Frame(f) if f.ack_scroll_seq == 3)) else { unreachable!() };
    assert_eq!(moved.scroll_offset.y, 160.);
}

#[test]
fn site_coalesces_layer_offsets_per_node_without_losing_the_document_scroll() {
    use SiteCommand::*;
    let layer = |nav_epoch, scroll_seq, node| SyncLayerScrolls { tab_id: 1, nav_epoch, doc_incarnation: 14, root: None, scroll_seq,
        layers: vec![(node, 0., scroll_seq as f32)] };
    let mut commands = Vec::new();
    for seq in 1..=300 {
        commands.push(SyncScroll { tab_id: 1, nav_epoch: 7, doc_incarnation: 14, scroll_seq: seq, x: 0., y: seq as f32 });
        commands.push(layer(7, seq, (seq % 2) as u32));
    }
    commands.push(layer(8, 301, 1));
    check_queues(commands, |batch| {
        let [SyncScroll { scroll_seq: 300, .. }, SyncLayerScrolls { scroll_seq: 300, layers, .. },
                SyncLayerScrolls { nav_epoch: 8, .. }] = batch else { panic!("{batch:?}") };
        assert_eq!(layers, &[(0, 0., 300.), (1, 0., 299.)]);
    });
}

#[test]
fn site_coalesces_both_resize_paths_without_crossing_input() {
    use SiteCommand::*;
    let mut commands = Vec::new();
    for width in 640..=720 {
        commands.push(Resize { tab_id: 1, width: width as f32, height: 480., dpi: 1. });
        commands.push(Page { tab_id: 1, cmd: PageCommand::Input(WebInputEvent::Resize {
            width: width as f32, height: 490., dpi: 2.,
        }) });
    }
    commands.push(Page { tab_id: 1, cmd: PageCommand::Input(WebInputEvent::MouseDown { x: 4., y: 7., button: 0, clicks: 1 }) });
    commands.push(Resize { tab_id: 1, width: 900., height: 540., dpi: 1. });
    check_queues(commands, |batch| assert!(matches!(batch, [
        Page { cmd: PageCommand::Input(WebInputEvent::Resize { width: 720., height: 490., dpi: 2. }), .. },
        Page { cmd: PageCommand::Input(WebInputEvent::MouseDown { .. }), .. },
        Resize { width: 900., .. },
    ]), "{batch:?}"));
}

#[test]
fn a_held_resize_samples_the_latest_adjacent_viewport_before_animation_and_observation() {
    use SiteCommand::*;
    for wire in [false, true] {
        let site = TestSite::fixed("resize-frame");
        site.load(r#"<style>body{margin:0}div{height:20px}</style><div></div><script>
            window.seen = [];
            const box = document.querySelector("div");
            new ResizeObserver(() => seen.push("box" + box.offsetWidth)).observe(box);
            let pending = false;
            addEventListener("resize", () => {
                seen.push("resize" + innerWidth);
                if (!pending) {
                    pending = true;
                    requestAnimationFrame(() => { pending = false; seen.push("frame" + box.offsetWidth); });
                }
            });
        </script>"#);
        site.eval("seen.length = 0");
        site.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, .. }, .. }));
        let resize = |width| Resize { tab_id: 1, width, height: 140., dpi: 1. };
        let render = |cycle_id| RenderOpportunity { tab_id: 1, cycle_id, vsync_ns: cycle_id };
        let page = |source| Page { tab_id: 1, cmd: eval(source) };
        let batch = queued(vec![resize(320.), render(1), resize(420.), page("seen.join(',')"),
            resize(520.), render(2), page("seen.join(',')"), resize(620.)], wire);
        let shared = &site.transport.shared;
        shared.inbox.lock().unwrap().commands.extend(batch);
        shared.ready.notify_one();
        let mut cycles = Vec::new();
        for (cycle, expected) in [(1, "resize320,resize420,frame420,box420"),
            (2, "resize320,resize420,frame420,box420,resize520,frame520,box520")]
        {
            let event = site.until(|e| {
                match e {
                    SiteEvent::Frame(f) if f.cycle_id > 0 => cycles.push((f.cycle_id, f.viewport.width)),
                    SiteEvent::RenderAck { cycle_id, .. } => cycles.push((*cycle_id, 0.)),
                    _ => {}
                }
                matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { .. }, .. })
            });
            assert!(matches!(&event, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, value, .. }, .. }
                if value == expected), "{event:?}");
            assert_eq!(cycles, [(cycle, if cycle == 1 { 420. } else { 520. })]);
            cycles.clear();
        }
    }
}

#[test]
fn site_preserves_the_geometry_observed_by_pointer_moves() {
    use SiteCommand::*;
    let mv = |x| Page { tab_id: 1, cmd: PageCommand::Input(WebInputEvent::MouseMove { x, y: 7. }) };
    let resize = |width| Resize { tab_id: 1, width, height: 480., dpi: 1. };
    let layer = |seq| SyncLayerScrolls { tab_id: 1, nav_epoch: 7, doc_incarnation: 14, root: None, scroll_seq: seq, layers: vec![(3, 0., seq as f32)] };
    let root = |seq| SyncScroll { tab_id: 1, nav_epoch: 7, doc_incarnation: 14, scroll_seq: seq, x: 0., y: seq as f32 };
    let render = RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 1 };
    check_queues(vec![resize(640.), render.clone(), resize(720.)], |batch| assert_eq!(batch.len(), 3));
    check_queues(vec![layer(1), render.clone(), layer(2)], |batch| assert_eq!(batch.len(), 3));
    check_queues(vec![root(1), render.clone(), root(2)], |batch| assert!(matches!(batch, [
        SyncScroll { scroll_seq: 1, .. }, RenderOpportunity { cycle_id: 1, .. }, SyncScroll { scroll_seq: 2, .. },
    ]), "{batch:?}"));
    let later = RenderOpportunity { tab_id: 1, cycle_id: 2, vsync_ns: 2 };
    check_queues(vec![root(1), render.clone(), root(2), later.clone()], |batch| assert!(matches!(batch, [
        SyncScroll { scroll_seq: 2, .. }, RenderOpportunity { cycle_id: 2, .. },
    ]), "{batch:?}"));
    check_queues(vec![resize(640.), render, resize(720.), later], |batch| assert!(matches!(batch, [
        Resize { width: 720., .. }, RenderOpportunity { cycle_id: 2, .. },
    ]), "{batch:?}"));
    check_queues(vec![mv(1.), resize(640.), mv(2.), resize(720.), mv(3.), layer(1), mv(4.),
        layer(2), mv(5.), root(3), mv(6.), root(4), mv(7.)], |batch| {
        assert_eq!(batch.len(), 13, "{batch:?}");
    });
}

#[test]
fn site_coalesces_scroll_and_render_without_crossing_query_or_tab_lifetime() {
    let scroll = |tab_id, scroll_seq| SiteCommand::SyncScroll { tab_id, nav_epoch: 0, doc_incarnation: 0, scroll_seq, x: 0., y: scroll_seq as f32 };
    let render = |cycle_id| SiteCommand::RenderOpportunity { tab_id: 1, cycle_id, vsync_ns: cycle_id };
    let commands = vec![
        scroll(1, 1), render(1), scroll(2, 1), scroll(1, 2), render(2),
        SiteCommand::Query { req_id: 7, tab_id: 1, query: SiteQuery::A11yPageState },
        scroll(1, 3), scroll(2, 2), SiteCommand::CloseTab { tab_id: 1 }, scroll(1, 1),
    ];
    let batch = queued(commands, false);
    let compact: Vec<_> = batch.into_iter().map(|r| r.unpack().unwrap().cmd).collect();
    assert!(matches!(compact.as_slice(), [
        SiteCommand::SyncScroll { tab_id: 1, scroll_seq: 2, .. }, SiteCommand::RenderOpportunity { cycle_id: 2, .. },
        SiteCommand::Query { req_id: 7, .. }, SiteCommand::SyncScroll { tab_id: 1, scroll_seq: 3, .. },
        SiteCommand::SyncScroll { tab_id: 2, scroll_seq: 2, .. }, SiteCommand::CloseTab { tab_id: 1 },
        SiteCommand::SyncScroll { tab_id: 1, scroll_seq: 1, .. },
    ]), "retained commands keep observation order: {compact:?}");
}

#[test]
fn site_coalesces_pointer_moves_up_to_a_press() {
    let input = |tab_id, input| SiteCommand::Page { tab_id, cmd: PageCommand::Input(input) };
    let mv = |tab_id, x| input(tab_id, WebInputEvent::MouseMove { x, y: 0. });
    let render = |cycle_id| SiteCommand::RenderOpportunity { tab_id: 1, cycle_id, vsync_ns: cycle_id };
    let commands = vec![
        mv(1, 1.), mv(2, 1.), render(1), mv(1, 2.), mv(1, 3.), input(1, WebInputEvent::MouseDown { x: 3., y: 0., button: 0, clicks: 1 }),
        mv(1, 4.), mv(1, 5.), mv(2, 2.), render(2), mv(1, 6.),
    ];
    let batch = queued(commands, false);
    let xs: Vec<_> = batch.into_iter().map(|r| r.unpack().unwrap()).filter_map(|r| match &r.cmd {
        SiteCommand::Page { tab_id, cmd: PageCommand::Input(WebInputEvent::MouseMove { x, .. }) } => Some((*tab_id, *x)),
        SiteCommand::Page { cmd: PageCommand::Input(WebInputEvent::MouseDown { .. }), .. } => Some((1, -1.)),
        _ => None,
    }).collect();
    assert_eq!(xs, [(1, 3.), (1, -1.), (2, 2.), (1, 6.)], "per tab, the newest move before the press and the newest after it");
}

#[test]
fn site_inbox_coalesces_on_enqueue_and_close_aborts_hung_tab_when_full() {
    let a = TestSite::fixed("full");
    a.eval("while(true){}");
    a.unresponsive();
    // Repeated SyncScroll / RenderOpportunity coalesce without filling INBOX_CAPACITY, each
    // newest one at the tail: `Render1, Scroll1, Render2` keeps `Scroll1, Render2`.
    for seq in 1..=300 {
        a.send(SiteCommand::SyncScroll { tab_id: 1, nav_epoch: 0, doc_incarnation: 0, scroll_seq: seq, x: 0., y: seq as f32 });
        a.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: seq, vsync_ns: seq });
    }
    let inbox = || a.transport.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).commands.iter().map(|r| match &r.cmd {
        Packet::Native(cmd) => cmd.clone(), Packet::Bytes(bytes) => crate::site_wire::codec::decode_command(bytes).unwrap(),
    }).collect::<Vec<_>>();
    let pending = inbox();
    assert!(matches!(pending.as_slice(), [SiteCommand::SyncScroll { scroll_seq: 300, .. }, SiteCommand::RenderOpportunity { cycle_id: 300, .. }]),
        "the newest scroll, then the newest render: {pending:?}");
    for wheel_seq in 1..=300 {
        a.send(SiteCommand::Wheel { tab_id: 1, nav_epoch: 2, doc_incarnation: 4, wheel_seq,
            dispatch: WheelDispatch::Continue, act: WheelAct::Scroll, prediction: None, x: 16., y: 29., dx: 0., dy: 2. });
    }
    for width in 901..=960 {
        a.send(SiteCommand::Resize { tab_id: 1, width: width as f32, height: 640., dpi: 1. });
    }
    for scroll_seq in 1..=300 {
        a.send(SiteCommand::SyncLayerScrolls { tab_id: 1, nav_epoch: 0, doc_incarnation: 0, root: None, scroll_seq, layers: vec![(3, 0., scroll_seq as f32)] });
    }
    assert!(matches!(inbox().as_slice(), [_, _,
        SiteCommand::Wheel { wheel_seq: 300, dy: 600., .. }, SiteCommand::Resize { width: 960., .. },
        SiteCommand::SyncLayerScrolls { scroll_seq: 300, layers, .. }] if layers == &[(3, 0., 300.)]),
        "one pending command per burst while the site cannot take any");
    // Fill inbox with non-coalescable barrier commands, then ensure CloseTab still aborts and succeeds.
    for i in 0..INBOX_CAPACITY {
        let _ = a.transport.send(SiteCommand::SetVisible { tab_id: 1, visible: i % 2 == 0 });
    }
    assert!(matches!(a.transport.send(SiteCommand::SetVisible { tab_id: 1, visible: true }), Err(SiteError::Busy)));
    while a.signal.try_recv().is_ok() {}
    a.send(SiteCommand::CloseTab { tab_id: 1 });
    let deadline = Instant::now() + WAIT;
    a.signal.recv_timeout(WAIT).expect("a full inbox wakes the UI as it drains");
    loop {
        match a.transport.query_sync(1, SiteQuery::InspectedNode, WAIT) {
            Err(SiteError::Busy) if Instant::now() < deadline => {
                a.signal.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("site made room");
            }
            other => {
                assert!(matches!(other, Err(SiteError::TabNotFound(1))), "expected TabNotFound(1), got {other:?}");
                break;
            }
        }
    }
}

/// A scripted page, laid out and idle.
fn wheel_page(html: &str) -> PageSession {
    let mut s = PageSession::new(VIEW, crate::RuntimeConfig::default());
    s.handle_command(load(html), &mut wt::FixedTextMeasurer);
    s.poll_until_idle(&mut wt::FixedTextMeasurer, WAIT);
    s
}

/// The value of `source`, which must not throw.
fn js(s: &mut PageSession, source: &str) -> String {
    s.handle_command(eval(source), &mut wt::FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => { assert!(ok, "{source} threw {value}"); Some(value) }
        _ => None,
    }).expect("an eval result")
}

fn wheel_at(s: &mut PageSession, x: f32, y: f32, dy: f32) {
    s.handle_command(PageCommand::Input(WebInputEvent::Wheel { x, y, dx: 0., dy }), &mut wt::FixedTextMeasurer);
}

#[test]
fn an_asked_wheel_scrolls_by_its_steps_alone_and_keeps_its_scroller() {
    let mut s = wheel_page("<!doctype html><style>body{margin:0;height:3000px}div{height:80px;overflow:auto}p{height:900px;margin:0}</style>
        <main style='height:60px'></main><div id=pane><p></div><script>
        var calls=[], stop=false; addEventListener('wheel',e=>{ calls.push(e.deltaY+':'+e.cancelable); if (stop) e.preventDefault() },{passive:false})</script>");
    let wheel = |s: &mut PageSession, act, dispatch, dy| {
        s.handle_wheel(act, dispatch, wt::Point::new(10., 20.), wt::Point::new(0., dy), &mut wt::FixedTextMeasurer);
        s.host.input.wheel_remainder.y
    };
    let state = "[scrollY,pane.scrollTop,...calls].join()";
    assert_eq!(wheel(&mut s, WheelAct::Ask, WheelDispatch::Start, 100.), 100., "let through, all of it is left to glide by");
    assert_eq!(js(&mut s, state), "0,0,100:true", "asking scrolls nothing");
    for _ in 0..5 { wheel(&mut s, WheelAct::Step, WheelDispatch::Continue, 20.); }
    assert_eq!(js(&mut s, state), "100,0,100:true", "the page keeps the wheel over the pane it brought to the pointer, unheard");
    js(&mut s, "stop=true");
    assert_eq!(wheel(&mut s, WheelAct::Ask, WheelDispatch::Continue, 30.), 0., "canceled");
    assert_eq!(js(&mut s, state), "100,0,100:true,30:true");
}

#[test]
fn a_delayed_child_remainder_neither_claims_nor_ends_the_physical_wheel_target() {
    let mut s = wheel_page("<body style='margin:0;height:700px'>
        <div id=a style='height:50px'></div><div id=b style='height:80px'></div><script>
        var calls='';
        for (let id of ['a','b']) document.getElementById(id).addEventListener('wheel',e=>{
            calls+=id; e.preventDefault();
        }, {passive:false})</script>");
    WheelDispatch::Start.deliver(&mut s, |s| wheel_at(s, 10., 20., 10.));
    js(&mut s, "scrollTo(0,50)");
    WheelDispatch::Chained.deliver(&mut s, |s| wheel_at(s, 10., 20., 10.));
    // Both physical wheels arrived together but the site spent a long
    // time in script before taking the second one off the wire.
    s.host.clock.advance(Duration::from_millis(600));
    WheelDispatch::Continue.deliver(&mut s, |s| wheel_at(s, 10., 20., 10.));
    assert_eq!(js(&mut s, "calls"), "aba");
    s.host.clock.advance(Duration::from_millis(600));
    WheelDispatch::ContinueProjected.deliver(&mut s, |s| wheel_at(s, 10., 20., 10.));
    s.host.clock.advance(Duration::from_millis(600));
    wheel_at(&mut s, 10., 20., 10.);
    assert_eq!(js(&mut s, "calls"), "abaab", "direct input still expires on the page clock");
}

/// What the page's next frame tells the compositor to leave to the page.
fn wheel_rects(s: &PageSession) -> Vec<wt::Rect> {
    ScrollRegions::default().non_passive(s, VIEW)
}

#[test]
fn list_wheels_respect_viewport_locks_and_inner_scrollers() {
    let prepared = |s: &PageSession| {
        let win = s.host.paint_cache.windowed().unwrap();
        assert!(win.can_compositor_shift());
        let mut list = win.list.clone();
        let shift = ScrollRegions::default().prepare_list(s, &mut list).0;
        (shift, list.content_size.height)
    };
    for selector in ["html", "body"] {
        let mut s = wheel_page(&format!("<!doctype html><style>{selector}{{overflow:hidden}}body{{margin:0;height:1000px}}
            #pane{{width:100px;height:80px;overflow:auto}}</style><div id=pane><div style='height:400px'></div></div>"));
        assert_eq!(prepared(&s), (false, VIEW.height), "no thumb for the locked axis");
        assert_eq!(js(&mut s, "scrollTo(0,20); scrollY"), "20");
        wheel_at(&mut s, 10., 10., 30.);
        wheel_at(&mut s, 180., 110., 50.);
        assert_eq!(js(&mut s, "document.getElementById('pane').scrollTop + ' ' + scrollY"), "30 20");
    }
    let open = wheel_page("<!doctype html><body style='margin:0;height:1000px;overflow-x:hidden'>open</body>");
    assert_eq!(prepared(&open), (true, 1000.), "no overflow along the locked axis");
}

#[test]
fn coalesced_wheels_chain_each_axis_after_partial_consumption() {
    for (behavior, expected) in [("auto", "20,100,20,10"), ("contain", "20,100,0,10"), ("none", "20,100,0,10")] {
        let mut s = wheel_page(&format!("<!doctype html><style>
            body{{margin:0;width:500px;height:420px}}
            #pane{{width:80px;height:80px;overflow:auto;overscroll-behavior-x:{behavior}}}
            </style><div id=pane><div style='width:100px;height:180px'></div></div>
            <script>pane.scrollTop=90</script>"));
        let read = "[pane.scrollLeft,pane.scrollTop,scrollX,scrollY].join()";
        assert_eq!(js(&mut s, read), "0,90,0,0");
        js(&mut s, "var calls=[], count=0;
            pane.addEventListener('wheel',e=>{ if (++count == 1) e.preventDefault() },{passive:false});
            pane.onscroll=()=>calls.push('inner'); onscroll=()=>calls.push('outer'); 0");
        let delta = PageCommand::Input(WebInputEvent::Wheel { x: 10., y: 10., dx: 40., dy: 20. });
        s.handle_command(delta.clone(), &mut wt::FixedTextMeasurer);
        assert_eq!(js(&mut s, read), "0,90,0,0");
        assert_eq!(s.host.input.wheel_remainder, wt::Point::ZERO);
        s.handle_command(delta, &mut wt::FixedTextMeasurer);
        assert_eq!(js(&mut s, read), expected, "{behavior}");
        assert_eq!(js(&mut s, "[count,...calls].join()"), "2,inner,outer");
        assert_eq!(s.host.input.wheel_remainder, wt::Point::ZERO);
    }
}

#[test]
fn site_wheel_projects_partial_deltas_through_scaled_and_turned_scrollports() {
    for (transform, size, expected) in [
        ("scale(2)", "width:80px;height:85px", "1,0,5,20"),
        ("matrix(0,1,-1,0,80,0)", "width:90px;height:80px", "1,10,0,20"),
    ] {
        let mut s = wheel_page(&format!("<!doctype html><style>
            body{{margin:0;height:420px}}#pane{{width:80px;height:80px;overflow:auto}}
            #wrap{{transform-origin:0 0;transform:{transform}}}</style>
            <div id=wrap><div id=pane><div style='{size}'></div></div></div>
            <script>var calls=0; pane.addEventListener('wheel',()=>calls++,{{passive:false}})</script>"));
        wheel_at(&mut s, 25., 20., 30.);
        assert_eq!(js(&mut s, "[calls,pane.scrollLeft,pane.scrollTop,scrollY].join()"), expected, "{transform}");
        assert_eq!(s.host.input.wheel_remainder, wt::Point::ZERO);
    }
}

#[test]
fn site_wheel_projects_a_change_of_heading_before_adding_deltas() {
    use WheelDispatch::*;
    let wheel = |wheel_seq, dispatch, dx, dy| SiteCommand::Wheel { tab_id: 1, nav_epoch: 2, doc_incarnation: 4,
        wheel_seq, dispatch, act: WheelAct::Scroll, prediction: None, x: 80., y: 40., dx, dy };
    check_queues(vec![wheel(1, Start, 5., 0.), wheel(2, ContinueProjected, 5., 0.),
        wheel(3, ContinueProjected, 0., 10.)], |batch| {
        assert_eq!(batch.len(), 2);
        let mut s = wheel_page("<!doctype html><style>
            body{margin:0}#pane{width:80px;height:80px;overflow:auto;overscroll-behavior:contain}
            #wrap{transform-origin:0 0;transform:matrix(1,1,-1,1,80,0)}</style>
            <div id=wrap><div id=pane><div style='height:160px'></div></div></div>");
        for cmd in batch {
            let SiteCommand::Wheel { dispatch, x, y, dx, dy, .. } = *cmd else { panic!() };
            dispatch.deliver(&mut s, |s| s.handle_command(
                PageCommand::Input(WebInputEvent::Wheel { x, y, dx, dy }), &mut wt::FixedTextMeasurer));
        }
        // The first leg hits the top and the second moves away from it.
        assert_eq!(js(&mut s, "pane.scrollTop"), "5");
    });
}

#[test]
fn projected_wheel_handoffs_keep_the_steps_that_reverse_at_the_parent() {
    use WheelDispatch::*;
    // Both wheels have exactly the same heading. The first fills the
    // pane and its remainder hits a root limit. The second leaves it.
    for (matrix, size, x, y, dx, dy, expected) in [
        ("1,1,-1,1,80,0", "100px;height:80px", 80., 40., 10., 30., "20,0,10,40"),
        ("1,1,1,2,0,0", "80px;height:90px", 40., 60., 0., 10., "0,10,0,10"),
    ] {
        let wheel = |wheel_seq, dispatch| SiteCommand::Wheel { tab_id: 1, nav_epoch: 2, doc_incarnation: 4,
            wheel_seq, dispatch, act: WheelAct::Scroll, prediction: None, x, y, dx, dy };
        let next = WheelDispatch::continuation(wt::input::WheelCoalescing::Separate);
        check_queues(vec![wheel(1, Start), wheel(2, next)], |batch| {
            assert_eq!(batch.len(), 2);
            let mut s = wheel_page(&format!("<!doctype html><style>
                body{{margin:0;width:500px;height:420px}}#pane{{width:80px;height:80px;overflow:auto}}
                #wrap{{transform-origin:0 0;transform:matrix({matrix})}}</style>
                <div id=wrap><div id=pane><div style='width:{size}'></div></div></div>"));
            for cmd in batch {
                let SiteCommand::Wheel { dispatch, .. } = *cmd else { panic!() };
                dispatch.deliver(&mut s, |s| s.handle_command(
                    PageCommand::Input(WebInputEvent::Wheel { x, y, dx, dy }), &mut wt::FixedTextMeasurer));
            }
            assert_eq!(js(&mut s, "[pane.scrollLeft,pane.scrollTop,scrollX,scrollY].join()"), expected, "{matrix}");
        });
        check_queues(vec![wheel(1, ChainedSeparate), wheel(2, ChainedSeparate)], |batch| assert_eq!(batch.len(), 2));
    }
}

#[test]
fn wheel_and_scene_scroll_handlers_see_all_offsets_before_they_can_change_them() {
    for scene in [false, true] {
        let mut s = wheel_page("<!doctype html><body style='margin:0;height:420px'>
            <div id=pane style='width:80px;height:80px;overflow:auto'><div style='height:90px'></div></div>
            <script>var seen=-1; pane.onscroll=()=>{seen=scrollY; scrollTo(0,35)}</script>");
        if scene {
            let pane = s.dom().get_element_by_id(s.host.page.doc, "pane").unwrap();
            let moves = [(crate::tree_build::layout_id(pane).0 + 1, wt::Point::new(0., 10.)), (0, wt::Point::new(0., 20.))];
            compositor_scrolls(&mut s, &mut SceneLane::new(), moves.into_iter(), &mut wt::FixedTextMeasurer);
        } else {
            wheel_at(&mut s, 25., 20., 30.);
        }
        assert_eq!(js(&mut s, "[seen,pane.scrollTop,scrollY].join()"), "20,10,35", "scene={scene}");
    }
}

#[test]
fn document_open_during_a_wheel_stops_default_scrolling_and_old_notifications() {
    for listener in ["wheel", "scroll"] {
        let mut s = wheel_page("<!doctype html><body style='margin:0;height:420px'>
            <div id=pane style='width:80px;height:80px;overflow:auto'><div style='height:90px'></div></div>");
        let before = (s.document, s.host.document_incarnation());
        js(&mut s, &format!("var calls=0; pane.addEventListener('{listener}',()=>{{
            document.open(); document.write('<!doctype html><body style=margin:0;height:500px>new'); document.close();
            document.body.offsetHeight; onscroll=()=>calls++;
        }},{{passive:false}}); 0"));
        wheel_at(&mut s, 25., 20., 30.);
        assert_eq!(before.0, s.document);
        assert_ne!(before.1, s.host.document_incarnation());
        assert_eq!(js(&mut s, "calls"), "0", "{listener}");
        if listener == "wheel" { assert_eq!(js(&mut s, "scrollY"), "0"); }
    }
}

#[test]
fn a_frame_wheel_can_fill_two_viewports_and_return_the_unused_delta() {
    for (behavior, scale, left) in [("auto", 1, 80.), ("auto", 2, 70.), ("contain", 1, 0.)] {
        let mut s = wheel_page(&format!("<!doctype html><style>
            html{{overscroll-behavior-y:{behavior}}}body{{margin:0;height:420px}}
            iframe{{display:block;border:0;width:100px;height:80px;transform-origin:0 0;transform:scale({scale})}}</style>
            <iframe id=f srcdoc='<!doctype html><body style=margin:0;height:90px>inside'></iframe>"));
        wheel_at(&mut s, 25., 20., 370.);
        assert_eq!(s.host.input.wheel_remainder, wt::Point::new(0., left));
        assert_eq!(js(&mut s, "[f.contentWindow.scrollY,scrollY].join()"), "10,280");
    }
}

#[test]
fn wheel_rects_are_reused_until_a_dependency_changes() {
    let mut s = wheel_page("<body style='margin:0;height:2000px'><div id=pad style='height:100px'>pad</div></body>");
    let mut regions = ScrollRegions::default();
    assert_eq!(regions.non_passive(&s, VIEW), Vec::new());
    regions.wheel_rects.as_mut().unwrap().1.push(wt::Rect::new(1., 2., 3., 4.));
    assert_eq!(regions.non_passive(&s, VIEW), vec![wt::Rect::new(1., 2., 3., 4.)], "nothing changed: the cached rects are returned");
    js(&mut s, "document.getElementById('pad').addEventListener('wheel', e => e.preventDefault(), { passive: false }); 0");
    assert_eq!(regions.non_passive(&s, VIEW), vec![wt::Rect::new(0., 0., 240., 100.)], "a new listener recomputes");
    js(&mut s, "scrollTo(0, 20); 0");
    assert_eq!(regions.non_passive(&s, VIEW), vec![wt::Rect::new(0., -20., 240., 100.)], "a scroll recomputes");
}

#[test]
fn intersection_callbacks_rearm_only_when_geometry_moved() {
    let page = |callback: &str| wheel_page(&format!("<body style='margin:0'><div id=t style='height:10px'>t</div><script>
        var calls = 0;
        new IntersectionObserver(() => {{ calls++; {callback} }}).observe(t);</script>"));
    let mut quiet = page("");
    assert_eq!(js(&mut quiet, "calls"), "1");
    assert!(!quiet.host.intersection_pending, "a callback that changed nothing leaves no wakeup behind");
    let mut moving = page("if (calls == 1) t.style.marginTop = '5000px';");
    assert_eq!(js(&mut moving, "calls"), "2", "a callback that moved its target is followed by another evaluation");
    assert!(!moving.host.intersection_pending);
}

#[test]
fn passive_wheel_listener_on_window_or_element_keeps_non_passive_rects_empty() {
    let mut s = wheel_page("<body style='margin:0;height:2000px'><div id=pad style='height:100px'>pad</div><script>
        var seen = [];
        var f = e => { e.preventDefault(); seen.push(e.defaultPrevented); };
        document.getElementById('pad').addEventListener('wheel', f, { passive: true });
        for (const t of [window, document, document.documentElement, document.body]) t.addEventListener('wheel', f);
        </script>");
    assert_eq!(wheel_rects(&s), Vec::new(), "explicit and default-passive listeners leave every wheel to the compositor");
    wheel_at(&mut s, 10., 10., 40.);
    assert_eq!(js(&mut s, "seen.join() + ' ' + scrollY"), "false,false,false,false,false 40",
        "every passive listener heard the wheel, preventDefault() did nothing and the page scrolled");
    js(&mut s, "document.body.addEventListener('wheel', f, { capture: true, passive: true }); 0");
    assert_eq!(wheel_rects(&s), Vec::new(), "an explicit passive root listener too");
}

#[test]
fn explicit_non_passive_root_wheel_listener_marks_full_viewport() {
    let mut s = wheel_page("<body style='margin:0;height:2000px'><div style='height:100px'>pad</div>\
        <iframe id=fr style='position:absolute;left:20px;top:30px;width:100px;height:50px;border:0' \
        srcdoc='<body style=\"margin:0;height:400px\"><div id=inner style=\"margin-top:10px;height:20px\">in</div></body>'></iframe>\
        <script>var n = 0; var f = e => { n++; e.preventDefault(); }; addEventListener('wheel', f, { passive: false });</script>");
    let full = vec![wt::Rect::new(0., 0., VIEW.width, VIEW.height)];
    assert_eq!(wheel_rects(&s), full, "a non-passive window listener may cancel any wheel");
    wheel_at(&mut s, 200., 120., 40.);
    assert_eq!(js(&mut s, "n + ' ' + scrollY"), "1 0", "its preventDefault() kept the page still");
    js(&mut s, "removeEventListener('wheel', f); 0");
    assert_eq!(wheel_rects(&s), Vec::new(), "a removed listener leaves the wheels to the compositor");
    wheel_at(&mut s, 200., 120., 40.);
    assert_eq!(js(&mut s, "n + ' ' + scrollY"), "1 40");
    js(&mut s, "addEventListener('wheel', f, { passive: false, once: true }); 0");
    assert_eq!(wheel_rects(&s), full);
    wheel_at(&mut s, 200., 120., 40.);
    assert_eq!(js(&mut s, "n + ' ' + scrollY"), "2 40", "the once listener cancelled its wheel");
    assert_eq!(wheel_rects(&s), Vec::new(), "and went with it");

    // A frame's listeners reach no further than its <iframe>, where the page shows it.
    js(&mut s, "scrollTo(0, 0); window.fw = document.getElementById('fr').contentWindow; fw.addEventListener('wheel', f, { passive: false }); 0");
    assert_eq!(wheel_rects(&s), vec![wt::Rect::new(20., 30., 100., 50.)], "the frame's window covers its box");
    js(&mut s, "fw.removeEventListener('wheel', f); fw.document.body.addEventListener('wheel', f, { passive: false }); 0");
    assert_eq!(wheel_rects(&s), vec![wt::Rect::new(20., 30., 100., 50.)], "so does its body");
    js(&mut s, "fw.document.body.removeEventListener('wheel', f); fw.document.getElementById('inner').addEventListener('wheel', f, { passive: false }); 0");
    assert_eq!(wheel_rects(&s), vec![wt::Rect::new(20., 40., 100., 20.)], "an element in it covers its own box");
    js(&mut s, "scrollTo(0, 20); 0");
    assert_eq!(wheel_rects(&s), vec![wt::Rect::new(20., 20., 100., 20.)], "which moves with the page's scroll");
    js(&mut s, "fw.scrollTo(0, 25); 0");
    assert_eq!(wheel_rects(&s), vec![wt::Rect::new(20., 10., 100., 5.)], "and the frame's, clipped to the frame");
    js(&mut s, "document.getElementById('fr').remove(); 0");
    assert_eq!(wheel_rects(&s), Vec::new(), "a removed frame's listeners hear no wheel");
}

#[test]
fn wheel_rects_cover_unqualified_iframe_fixed_child_transform_box_and_contents_pseudo() {
    // 1. Unqualified addEventListener inside an iframe targets FrameWindow, not TopWindow.
    let s = wheel_page("<body style='margin:0;height:2000px'>\
        <iframe style='position:absolute;left:10px;top:20px;width:90px;height:40px;border:0' \
        srcdoc='<script>addEventListener(\"wheel\", e => e.preventDefault(), { passive: false });</script>'></iframe>\
        <iframe style='display:none' srcdoc='<div id=hid></div><script>document.getElementById(\"hid\").addEventListener(\"wheel\", e => e.preventDefault(), { passive: false });</script>'></iframe></body>");
    assert_eq!(wheel_rects(&s), vec![wt::Rect::new(10., 20., 90., 40.)], "unqualified iframe listener stays scoped to iframe, display:none iframe ignored");

    // 2. Fixed child inside wrapper, transform-box: content-box, and display:contents ::before.
    let s = wheel_page("<style>#wrap{width:30px;height:10px}#fix{position:fixed;left:150px;top:90px;width:50px;height:30px}\
        #tb{position:absolute;left:0;top:40px;width:40px;height:20px;padding-left:20px;transform-box:content-box;transform:translateX(100%)}\
        #dc{display:contents}#dc::before{content:'';display:block;width:60px;height:15px}</style>\
        <body style='margin:0;height:2000px'>\
        <div id=dc></div>\
        <div id=wrap><div id=fix></div></div>\
        <div id=tb></div>\
        <script>for (const id of ['dc','wrap','tb']) document.getElementById(id).addEventListener('wheel', e => e.preventDefault(), { passive: false });</script></body>");
    let rects = wheel_rects(&s);
    assert!(rects.contains(&wt::Rect::new(0., 0., 60., 15.)), "display:contents ::before covered: {rects:?}");
    assert!(rects.contains(&wt::Rect::new(150., 90., 50., 30.)), "fixed descendant inside wrapper covered: {rects:?}");
    assert!(rects.contains(&wt::Rect::new(40., 40., 60., 20.)), "transform-box:content-box uses content width (40px): {rects:?}");
    assert!(!rects.contains(&wt::Rect::new(0., 0., VIEW.width, VIEW.height)), "did not fall back to full viewport: {rects:?}");
}

/// Heap releases of the one site that counts them.
static HEAP_RELEASES: AtomicU64 = AtomicU64::new(0);

fn count_heap_release() { HEAP_RELEASES.fetch_add(1, Ordering::Relaxed); }

/// A hidden tab hibernates: its last frame, scroll regions, paint index and lists and text
/// measures go, its script heap is collected and the allocator gives pages back, while its
/// page (script state and DOM) lives on, building no frame for its changes. Shown again it
/// paints a fresh frame of the page as it is at once. A late hibernation of a shown tab does
/// nothing; closing a tab gives pages back too.
#[test]
fn site_hibernation_sheds_frame_caches_keeps_page_and_repaints_on_show() {
    let page = "<body style='height:2000px'><p id=p>kept</p><script>window.state = { n: 41 };\
        document.getElementById('p').dataset.mark = 'y'; for (let i = 0; i < 20000; i++) ({ junk: [i] });</script>";
    let grow = "Object.assign(document.body.appendChild(document.createElement('div')).style, { height: '9px', background: 'red' })";
    let sink = TestSite::fixed("hibernate-sink");
    let mut tab = TabState::new(PageSession::new(VIEW, crate::RuntimeConfig::default()));
    let m = &mut TestMeasurer::default();
    let events = tab.session.handle_command(load(page), m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    assert!(tab.last_frame.is_some() && tab.session.display_list().is_some() && tab.regions.plan.is_some());
    assert!(!tab.hibernate() && tab.last_frame.is_some(), "a shown tab keeps everything");

    tab.visible = false;
    tab.session.set_visibility(false, m);
    let runs = tab.session.js_heap_stats().map(|h| h.gc_runs);
    assert!(tab.hibernate() && tab.session.hibernated);
    let host = &mut tab.session.host;
    assert!(tab.last_frame.is_none() && tab.regions.plan.is_none() && tab.regions.nested.is_none());
    assert!(host.paint_cache.frame_list().is_none() && host.paint_cache.take_index().is_none());
    assert!(tab.session.js_heap_stats().map(|h| h.gc_runs) > runs, "the script heap was collected");
    let alive = js(&mut tab.session, "window.state.n + 1 + document.getElementById('p').dataset.mark");
    assert_eq!(alive, "42y", "script state and DOM survive");
    let events = tab.session.handle_command(eval(grow), m);
    tab.publish(2, events, false, m, &sink.transport.shared);
    assert!(tab.last_frame.is_none() && tab.session.display_list().is_none(), "a change while hibernated paints nothing");

    // Through the site's thread: hidden and hibernated, then shown with a fresh frame.
    let site = TestSite::with_release("hibernate", Box::new(wt::FixedTextMeasurer), Some(count_heap_release), Duration::from_secs(20));
    site.load(page);
    let shown = |e: &SiteEvent| matches!(e, SiteEvent::Frame(f) if f.tab_id == 1);
    let SiteEvent::Frame(before) = site.until(shown) else { unreachable!() };
    let released = HEAP_RELEASES.load(Ordering::Relaxed);
    site.send(SiteCommand::SetVisible { tab_id: 1, visible: false });
    site.send(SiteCommand::HibernateTab { tab_id: 1 });
    site.query(SiteQuery::A11yPageState).unwrap();
    assert_eq!(HEAP_RELEASES.load(Ordering::Relaxed), released + 1, "hibernation gives pages back");
    while site.transport.try_recv().is_some() {}
    site.eval(grow);
    site.query(SiteQuery::A11yPageState).unwrap();
    while let Some(event) = site.transport.try_recv() { assert!(!shown(&event), "no frame while hibernated"); }
    site.send(SiteCommand::SetVisible { tab_id: 1, visible: true });
    let SiteEvent::Frame(after) = site.until(shown) else { unreachable!() };
    assert_ne!(after.structure_gen, before.structure_gen, "a fresh list, painted on show");
    assert!(after.display_list.items.len() > before.display_list.items.len(), "of the page changed while hidden");
    site.send(SiteCommand::HibernateTab { tab_id: 1 });
    site.eval("document.title = String(window.state.n + 1)");
    site.until(|e| matches!(e, SiteEvent::ChromeSnapshot { title, .. } if title == "42"));
    assert_eq!(HEAP_RELEASES.load(Ordering::Relaxed), released + 1, "a late hibernation of a shown tab does nothing");
    site.send(SiteCommand::CloseTab { tab_id: 1 });
    assert!(matches!(site.query(SiteQuery::A11yPageState), Err(SiteError::TabNotFound(1))));
    assert_eq!(HEAP_RELEASES.load(Ordering::Relaxed), released + 2, "closing a tab gives pages back");
}

/// Free pages go back in a pause of the site's work, at most once an interval, and not at all
/// after work that freed little. What a page without pauses freed goes back late, not never.
#[test]
fn heap_trim_waits_for_a_pause_and_an_interval() {
    static RELEASES: AtomicU64 = AtomicU64::new(0);
    let (ms, interval) = (Duration::from_millis, Duration::from_secs(20));
    let start = Instant::now();
    let site = || HeapTrim::new(Some(|| { RELEASES.fetch_add(1, Ordering::Relaxed); }), interval, start);
    let mut trim = site();
    let later = start + interval * 2;
    trim.turn(later, later + ms(10), false);
    assert_eq!(trim.due(), None, "light work leaves nothing to give back");
    trim.turn(later, later + ms(600), false);
    assert_eq!(trim.due(), Some(later + ms(1100)), "the pause after heavy work");
    trim.turn(later + ms(700), later + ms(700), true);
    assert_eq!(trim.due(), Some(later + ms(1200)), "the pause after a navigation");
    for n in 1..100 { trim.turn(later + ms(700 + 100 * n), later + ms(700 + 100 * n), n % 9 == 0); }
    assert_eq!(trim.due(), Some(later + ms(5700)), "a page that never pauses");
    trim.release();
    assert_eq!((RELEASES.load(Ordering::Relaxed), trim.due()), (1, None));

    let mut trim = site();
    trim.last = later + ms(600);
    trim.turn(later, later + ms(700), false);
    assert_eq!(trim.due(), None, "work before a release in the same turn is done with");

    let mut trim = site();
    trim.turn(start, start + ms(600), true);
    assert_eq!(trim.due(), Some(start + interval), "no sooner than an interval after the last");
    let mut none = HeapTrim::new(None, interval, start);
    none.turn(start, start + ms(600), true);
    assert_eq!(none.due(), None);
}

#[test]
fn a_shown_tab_gives_pages_back_after_a_navigation_and_a_large_collection() {
    static RELEASES: AtomicU64 = AtomicU64::new(0);
    let mut tab = TabState::new(PageSession::new(VIEW, crate::RuntimeConfig::default()));
    let m = &mut TestMeasurer::default();
    tab.session.handle_command(load("<script>window.big = new Uint8Array(40 << 20)</script>"), m);
    assert!(tab.freed_memory() && !tab.freed_memory(), "a new document, once");
    tab.session.handle_command(eval("window.big = null"), m);
    tab.session.collect_garbage();
    assert!(tab.freed_memory() && !tab.freed_memory(), "a script heap that shrank, once");

    // Memory pressure releases by itself: what it collects asks for no second release.
    let config = SiteTransportConfig::default();
    let (shared, _events) = Shared::channel(true, None, config.unresponsive_threshold);
    let trim = HeapTrim::new(None, config.heap_trim_interval, Instant::now());
    let mut worker = SiteWorker::new(shared, config.services, trim, config.create_session, config.stack_size, Box::new(wt::FixedTextMeasurer));
    worker.make_tab(1, VIEW);
    let tab = worker.tabs.get_mut(&1).unwrap();
    tab.session.handle_command(load("<script>window.big = new Uint8Array(40 << 20)</script>"), m);
    tab.freed_memory();
    tab.session.handle_command(eval("window.big = null"), m);
    worker.broadcast(SiteCommand::MemoryPressure(crate::MemoryPressureLevel::Critical));
    let tab = worker.tabs.get_mut(&1).unwrap();
    assert!(tab.heap.1 < 40 << 20, "the pressure collected it");
    assert!(!tab.freed_memory());

    let interval = Duration::from_millis(80);
    let site = TestSite::with_release("trim", Box::new(wt::FixedTextMeasurer), Some(|| { RELEASES.fetch_add(1, Ordering::Relaxed); }), interval);
    let released = |more_than: u64| {
        let deadline = Instant::now() + WAIT;
        while RELEASES.load(Ordering::Relaxed) <= more_than {
            assert!(Instant::now() < deadline, "no release");
            thread::sleep(Duration::from_millis(1));
        }
    };
    released(0);
    thread::sleep(interval * 2);
    let idle = RELEASES.load(Ordering::Relaxed);
    thread::sleep(interval * 2);
    assert_eq!(RELEASES.load(Ordering::Relaxed), idle, "an idle site does not wake for it");
    site.load("<p>next</p>");
    released(idle);
}

#[test]
fn thread_site_transport_trace_recorder_verifies_live_scroll_render_and_navigation_traffic() {
    let site = TestSite::fixed("trace-check");
    site.transport.enable_trace_check();
    let tall = format!("<body style='margin:0'>{}</body>", "<div style='height:40px'>row</div>".repeat(60));
    site.load(&tall);
    let SiteEvent::Frame(first) = site.until(|e| matches!(e, SiteEvent::Frame(f) if f.tab_id == 1)) else { unreachable!() };
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::Vsync { tab_id: 1 });
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::DeadlinePresent {
        tab_id: 1,
        nav_epoch: Some(first.nav_epoch),
        scroll_y: first.scroll_offset.y,
        resources: crate::protocol_check::display_list_resources(&first.display_list),
    });
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::GpuFrameDone { tab_id: 1 });

    // Multi-turn scroll + render cycle exchange.
    site.send(SiteCommand::SyncScroll { tab_id: 1, nav_epoch: first.nav_epoch, doc_incarnation: first.doc_incarnation, scroll_seq: 1, x: 0.0, y: 120.0 });
    site.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 1, vsync_ns: 16_000_000 });
    let SiteEvent::Frame(scrolled) = site.until(|e| matches!(e, SiteEvent::Frame(f) if f.tab_id == 1 && f.ack_scroll_seq == 1 && f.cycle_id == 1)) else { unreachable!() };
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::Vsync { tab_id: 1 });
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::DeadlinePresent {
        tab_id: 1,
        nav_epoch: Some(scrolled.nav_epoch),
        scroll_y: 120.0,
        resources: crate::protocol_check::display_list_resources(&scrolled.display_list),
    });
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::GpuFrameDone { tab_id: 1 });
    site.transport.record_trace_event(crate::protocol_check::ProtocolEvent::Quiescent { tab_id: 1 });

    let events = site.transport.trace_events();
    assert!(events.iter().any(|e| matches!(e, crate::protocol_check::ProtocolEvent::SendScroll { scroll_seq: 1, .. })));
    assert!(events.iter().any(|e| matches!(e, crate::protocol_check::ProtocolEvent::SendRenderOpp { cycle_id: 1, .. })));
    assert!(events.iter().any(|e| matches!(e, crate::protocol_check::ProtocolEvent::SiteCommit { ack_scroll_seq: 1, cycle_id: 1, .. })));
    assert_eq!(site.transport.check_protocol_trace(), Ok(()), "live transport trace must pass with 0 violations");
}

#[test]
fn w2a_sync_layer_scrolls_and_iframe_media_perm() {
    // The browser's native_backend_tests covers the permission response on the original wire.
    use crate::site_wire::codec::{decode_command, encode_command};
    let markup = "<div id='port' style='height:60px;overflow:auto'><div style='height:480px'>inside</div></div>";
    let layout = wheel_page(markup);
    let node = layout.paint_tree().nodes.iter().find(|n| n.max_scroll().y >= 120.).unwrap().id.unwrap();
    let site = TestSite::fixed("layer-scroll");
    site.load(markup);
    let SiteEvent::Frame(frame) = site.until(|e| matches!(e, SiteEvent::Frame(_))) else { unreachable!() };
    for (seq, epoch, y, expected) in [(1, frame.nav_epoch, 120., "120"), (2, frame.nav_epoch + 1, 200., "120"),
        (0, frame.nav_epoch, 30., "120")] {
        let wire = encode_command(&SiteCommand::SyncLayerScrolls { tab_id: 1, nav_epoch: epoch, doc_incarnation: frame.doc_incarnation, root: None, scroll_seq: seq,
            layers: vec![(node.0, 0., y)] }).unwrap();
        site.send(decode_command(&wire).unwrap());
        site.eval("document.getElementById('port').scrollTop");
        let result = site.until(|e| matches!(e, SiteEvent::Page { event: PageEvent::EvalResult { .. }, .. }));
        assert!(matches!(&result, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, value, .. }, .. }
            if value == expected), "{result:?}");
    }
}

#[test]
fn frozen_placement_waits_for_its_thaw() {
    use crate::site_wire::codec::{decode_command, decode_event, encode_command, encode_event};
    let site = TestSite::fixed("freeze");
    let page = "<p>kept</p><script>window.seen = [];
        onpagehide = e => seen.push('hide:' + e.persisted); onpageshow = e => seen.push('show:' + e.persisted);</script>";
    site.send(SiteCommand::PlaceTab { tab_id: 2, site: SiteKey("freeze".into()), history: Arc::new(crate::History::default().for_site(|_| true)),
        documents: 0, load: crate::site_wire::SiteLoad::Html { base_url: "https://example.test/".into(), html: page.into() },
        viewport: VIEW, dpi: 1., dark: false, network_tools_open: false });
    let mut history = crate::History::default();
    site.until(|e| {
        if let SiteEvent::History { tab_id: 2, updates, .. } = e { for update in updates.clone() { history.apply(update); } }
        matches!(e, SiteEvent::Frame(f) if f.tab_id == 2)
    });
    let document = history.current().expect("the page's entry").document;
    site.send(SiteCommand::FreezeTab { tab_id: 2 });
    let outcome = site.until(|e| matches!(e, SiteEvent::FreezeOutcome { tab_id: 2, .. }));
    assert!(matches!(outcome, SiteEvent::FreezeOutcome { eligible: true, approx_bytes, document: d, .. } if approx_bytes > 0 && d == document), "{outcome:?}");

    // Frozen: a render cycle is answered without a frame, queries find no page, and its commands wait for nobody.
    site.send(SiteCommand::RenderOpportunity { tab_id: 2, cycle_id: 1, vsync_ns: 0 });
    site.until(|e| matches!(e, SiteEvent::RenderAck { tab_id: 2, cycle_id: 1, .. }));
    assert!(matches!(site.transport.query_sync(2, SiteQuery::A11yPageState, WAIT), Err(SiteError::TabNotFound(2))));
    site.send(SiteCommand::Page { tab_id: 2, cmd: eval("seen.push('ran')") });
    site.send(SiteCommand::ThawTab { tab_id: 2, history: Arc::new(history.for_site(|_| true)), documents: document,
        index: history.cursor(), viewport: VIEW, dpi: 1., dark: false, visible: true, network_tools_open: false });
    site.send(SiteCommand::Page { tab_id: 2, cmd: eval("seen.join()") });
    let result = site.until(|e| matches!(e, SiteEvent::Page { tab_id: 2, event: PageEvent::EvalResult { .. }, .. }));
    assert!(matches!(&result, SiteEvent::Page { event: PageEvent::EvalResult { ok: true, value, .. }, .. }
        if value.ends_with("hide:true,show:true")), "the same realm goes on: {result:?}");

    // News it cannot take while frozen lets the page go.
    site.send(SiteCommand::FreezeTab { tab_id: 2 });
    site.until(|e| matches!(e, SiteEvent::FreezeOutcome { tab_id: 2, eligible: true, .. }));
    site.send(SiteCommand::DeliverStorageEvent { tab_id: 2, origin: "https://example.test".into(), key: Some("k".into()),
        old_value: None, new_value: Some("v".into()), url: "https://example.test/".into() });
    site.until(|e| matches!(e, SiteEvent::FreezeOutcome { tab_id: 2, eligible: false, approx_bytes: 0, .. }));
    site.send(SiteCommand::CloseTab { tab_id: 2 });
    assert!(matches!(site.transport.query_sync(2, SiteQuery::A11yPageState, WAIT), Err(SiteError::TabNotFound(2))));

    // The wire carries all three.
    let thaw = SiteCommand::ThawTab { tab_id: 2, history: Arc::new(history), documents: 3, index: 1, viewport: VIEW, dpi: 2.,
        dark: true, visible: false, network_tools_open: true };
    assert!(matches!(decode_command(&encode_command(&thaw).unwrap()).unwrap(), SiteCommand::ThawTab { tab_id: 2, documents: 3, index: 1,
        dpi, dark: true, visible: false, network_tools_open: true, .. } if dpi == 2.));
    assert!(matches!(decode_command(&encode_command(&SiteCommand::FreezeTab { tab_id: 7 }).unwrap()).unwrap(), SiteCommand::FreezeTab { tab_id: 7 }));
    let outcome = SiteEvent::FreezeOutcome { tab_id: 2, document: 5, eligible: true, approx_bytes: 1 << 20 };
    assert!(matches!(decode_event(&encode_event(&outcome).unwrap()).unwrap(),
        SiteEvent::FreezeOutcome { tab_id: 2, document: 5, eligible: true, approx_bytes: 1048576 }));
}
