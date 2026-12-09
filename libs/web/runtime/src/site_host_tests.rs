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
        let (wake, signal) = mpsc::sync_channel(1);
        let config = SiteTransportConfig {
            site_key: SiteKey(name.into()), unresponsive_threshold: Duration::from_millis(25),
            services: BrowserServicesHandle::from_config(crate::RuntimeConfig {
                script_ops_budget: u64::MAX, turn_ops_budget: u64::MAX, fetch_workers: 1, ..Default::default()
            }),
            ui_wake: Some(Arc::new(move || { let _ = wake.try_send(()); })),
            ..Default::default()
        };
        let transport = ThreadSiteTransport::spawn(config, measurer).unwrap();
        let site = Self { transport, signal };
        site.send(SiteCommand::OpenTab { tab_id: 1, url: "about:blank".into(), viewport: VIEW, dpi: 1., dark: false });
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
        SiteEvent::Resources { tab_id: 1, ops } => {
            for op in ops {
                match op {
                    ResourceOp::Clear => { cleared = true; canvases.clear(); images.clear(); }
                    ResourceOp::PutCanvasRgba { handle, .. } => { canvases.insert(*handle); }
                    ResourceOp::PutImageRgba { handle, .. } => { images.insert(*handle); }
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
        SiteEvent::Resources { tab_id: 2, ops } => {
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
fn site_timer_wakes_without_a_compositor_command() {
    let a = TestSite::fixed("timer");
    a.eval("setTimeout(() => { document.title = 'timer fired' }, 15)");
    a.until(|event| matches!(event, SiteEvent::ChromeSnapshot { title, .. } if title == "timer fired"));
    a.eval("requestAnimationFrame(() => { document.title = 'frame fired' })");
    a.until(|event| matches!(event, SiteEvent::NeedsRender { has_raf: true, .. }));
    a.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: 17, vsync_ns: 10 });
    a.until(|event| matches!(event, SiteEvent::ChromeSnapshot { title, .. } if title == "frame fired"));
}

#[test]
fn site_coalesces_scroll_and_render_without_crossing_query_or_tab_lifetime() {
    let scroll = |tab_id, scroll_seq| SiteCommand::SyncScroll { tab_id, nav_epoch: 0, scroll_seq, x: 0., y: scroll_seq as f32 };
    let render = |cycle_id| SiteCommand::RenderOpportunity { tab_id: 1, cycle_id, vsync_ns: cycle_id };
    let commands = vec![
        scroll(1, 1), render(1), scroll(2, 1), scroll(1, 2), render(2),
        SiteCommand::Query { req_id: 7, tab_id: 1, query: SiteQuery::A11yPageState },
        scroll(1, 3), scroll(2, 2), SiteCommand::CloseTab { tab_id: 1 }, scroll(1, 1),
    ];
    let mut batch = commands.into_iter().map(|cmd| Request { cmd, sync: false }).collect();
    coalesce(&mut batch);
    let compact: Vec<_> = batch.into_iter().map(|r| r.cmd).collect();
    assert!(matches!(compact.as_slice(), [
        SiteCommand::SyncScroll { tab_id: 1, scroll_seq: 2, .. }, SiteCommand::RenderOpportunity { cycle_id: 2, .. },
        SiteCommand::Query { req_id: 7, .. }, SiteCommand::SyncScroll { tab_id: 1, scroll_seq: 3, .. },
        SiteCommand::SyncScroll { tab_id: 2, scroll_seq: 2, .. }, SiteCommand::CloseTab { tab_id: 1 },
        SiteCommand::SyncScroll { tab_id: 1, scroll_seq: 1, .. },
    ]), "retained commands keep observation order: {compact:?}");
}

#[test]
fn site_inbox_coalesces_on_enqueue_and_close_aborts_hung_tab_when_full() {
    let a = TestSite::fixed("full");
    a.eval("while(true){}");
    a.unresponsive();
    // Repeated SyncScroll / RenderOpportunity coalesce without filling INBOX_CAPACITY, each
    // newest one at the tail: `Render1, Scroll1, Render2` keeps `Scroll1, Render2`, as `coalesce`.
    for seq in 1..=300 {
        a.send(SiteCommand::SyncScroll { tab_id: 1, nav_epoch: 0, scroll_seq: seq, x: 0., y: seq as f32 });
        a.send(SiteCommand::RenderOpportunity { tab_id: 1, cycle_id: seq, vsync_ns: seq });
    }
    let inbox: Vec<_> = a.transport.shared.inbox.lock().unwrap_or_else(|e| e.into_inner()).commands.iter().map(|r| r.cmd.clone()).collect();
    assert!(matches!(inbox.as_slice(), [SiteCommand::SyncScroll { scroll_seq: 300, .. }, SiteCommand::RenderOpportunity { cycle_id: 300, .. }]),
        "the newest scroll, then the newest render: {inbox:?}");
    // Fill inbox with non-coalescable barrier commands, then ensure CloseTab still aborts and succeeds.
    for i in 0..INBOX_CAPACITY {
        let _ = a.transport.send(SiteCommand::SetVisible { tab_id: 1, visible: i % 2 == 0 });
    }
    assert!(matches!(a.transport.send(SiteCommand::SetVisible { tab_id: 1, visible: true }), Err(SiteError::Busy)));
    a.send(SiteCommand::CloseTab { tab_id: 1 });
    let deadline = Instant::now() + WAIT;
    loop {
        match a.transport.query_sync(1, SiteQuery::InspectedNode, WAIT) {
            Err(SiteError::Busy) if Instant::now() < deadline => thread::yield_now(),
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

/// What the page's next frame tells the compositor to leave to the page.
fn wheel_rects(s: &PageSession) -> Vec<wt::Rect> {
    ScrollRegions::default().non_passive(s, VIEW)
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
