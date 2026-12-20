//! What the user sees of a page while it loads and scrolls: the first frame of a document
//! waits for its style sheets (no flash of an unstyled page), and a host's scroll bar moves
//! the viewport through `PageSession::scroll_viewport_to`.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayItem, DisplayList, FixedTextMeasurer, PageCommand, PageEvent, Point, ScrollId, Size};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);
/// The longest a first frame may wait for style sheets.
const FIRST_PAINT_WAIT: Duration = Duration::from_millis(300);

const OLD: &str = "<title>Old</title><style>body{background:#102030}</style><p>Old</p>";
const NEW: &str = "<title>New</title><link rel=stylesheet href=/held.css>\
    <svg width=10 height=10><rect width=10 height=10 /></svg><p>New</p>";
const NAVY: Color = Color::rgb(0, 0, 128);

/// The mock's routes, with `/held.css` answered only once the gate opens or its sender is gone.
struct Network {
    mock: MockTransport,
    gate: Mutex<mpsc::Receiver<()>>,
}

impl NetTransport for Network {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        if request.url.path() == "/held.css" {
            let _ = self.gate.lock().unwrap().recv_timeout(WAIT);
        }
        self.mock.round_trip(request, limits)
    }
}

struct Tab {
    page: PageSession,
    wake: mpsc::Receiver<()>,
    /// Sends the held style sheet on its way.
    open: mpsc::Sender<()>,
}

/// A tab on a site that serves `NEW` at `/new` and holds its style sheet back.
fn tab() -> Tab {
    let mut mock = MockTransport::default();
    for (path, mime, body) in [("new", "text/html", NEW), ("held.css", "text/css", "body{background:#000080}")] {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers = [("content-type", mime)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        mock.insert("GET", &Url::parse(&format!("{BASE}{path}")).unwrap(), response);
    }
    let (open, gate) = mpsc::channel();
    let (woken, wake) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || {
            let _ = woken.send(());
        })),
        ..RuntimeConfig::default()
    };
    let page = PageSession::with_transport(Size::new(800.0, 600.0), config, Network { mock, gate: Mutex::new(gate) });
    Tab { page, wake, open }
}

impl Tab {
    fn command(&mut self, command: PageCommand) -> Vec<RuntimeEvent> {
        self.page.handle_command(command, &mut FixedTextMeasurer)
    }

    fn load(&mut self, html: &str) -> Vec<RuntimeEvent> {
        self.command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() })
    }

    /// Polls the page, an answer at a time, until `done` holds of the events gathered.
    fn pump(&mut self, mut events: Vec<RuntimeEvent>, done: impl Fn(&PageSession, &[RuntimeEvent]) -> bool) -> Vec<RuntimeEvent> {
        let deadline = Instant::now() + WAIT;
        loop {
            events.extend(self.page.poll(&mut FixedTextMeasurer));
            if done(&self.page, &events) {
                return events;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            self.wake.recv_timeout(left).expect("the page got its answer in time");
        }
    }

    /// Goes to `/new` and takes the turns up to its document's arrival; its style sheet is held.
    fn open_new(&mut self) -> Vec<RuntimeEvent> {
        let events = self.command(PageCommand::Navigate { url: format!("{BASE}new") });
        self.pump(events, |page, _| page.title() == "New")
    }

    fn eval(&mut self, source: &str) -> String {
        let events = self.command(PageCommand::EvalJs { id: 1, source: source.into() });
        let result = events.into_iter().find_map(|event| match event {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
            _ => None,
        });
        match result.expect("an EvalJs result") {
            (true, value) => value,
            (false, error) => panic!("{source} threw {error}"),
        }
    }
}

fn frames(events: &[RuntimeEvent]) -> Vec<&DisplayList> {
    events.iter().filter_map(|event| match event { RuntimeEvent::Page(PageEvent::Frame(list)) => Some(list), _ => None }).collect()
}

fn resources(events: &[RuntimeEvent]) -> Vec<&ResourceOp> {
    events.iter().filter_map(|event| match event { RuntimeEvent::Resource(op) => Some(op), _ => None }).collect()
}

fn place(events: &[RuntimeEvent], what: &str, of: impl Fn(&RuntimeEvent) -> bool) -> usize {
    events.iter().position(of).unwrap_or_else(|| panic!("no {what} among the events"))
}

fn is_frame(event: &RuntimeEvent) -> bool {
    matches!(event, RuntimeEvent::Page(PageEvent::Frame(_)))
}

fn is_clear(event: &RuntimeEvent) -> bool {
    matches!(event, RuntimeEvent::Resource(ResourceOp::Clear))
}

fn shows(list: &DisplayList, wanted: &str) -> bool {
    list.text_runs().any(|run| run.text.contains(wanted))
}

fn viewport_offset(list: &DisplayList) -> Point {
    let root = list.items.iter().find_map(|item| match item {
        DisplayItem::PushScroll { id: ScrollId(0), offset } => Some(*offset),
        _ => None,
    });
    root.expect("the viewport's scroll in the list")
}

#[test]
fn stylesheet_fetch_holds_first_paint_until_css_arrives() {
    let mut tab = tab();
    let old = tab.load(OLD);
    assert!(frames(&old).iter().any(|list| shows(list, "Old")), "the page before is on screen");
    // Measure both documents so the first compilation of the script bindings is
    // outside the new document's real-time first-paint deadline.
    let measure = "document.querySelector('p').getBoundingClientRect().height > 0";
    assert_eq!(tab.eval(measure), "true", "script can measure the previous page");

    // The new document is here, its style sheet is not: the host hears of no frame and of no
    // resource change, so it keeps showing the page before, pictures and all.
    let waiting = tab.open_new();
    assert!(frames(&waiting).is_empty(), "no unstyled frame while the style sheet is on its way");
    assert!(resources(&waiting).is_empty(), "the page before keeps its resources: {:?}", resources(&waiting));
    assert!(tab.page.is_loading(), "the load goes on");
    // Layout and script go on as ever; only the frame's way out is held.
    assert!(tab.page.display_list().is_some_and(|list| shows(list, "New")), "the new page is laid out");
    assert_eq!(tab.eval(measure), "true", "script can measure it");
    let wake = tab.page.next_wakeup().expect("the host is woken when the wait is over");
    assert!(wake <= FIRST_PAINT_WAIT, "woken at the deadline, not after: {wake:?}");

    // The style sheet arrives: the old page's resources go, the new page's come, and its first
    // frame, styled, follows them in the same turn.
    tab.open.send(()).unwrap();
    let shown = tab.pump(Vec::new(), |_, events| events.iter().any(is_frame));
    let clear = place(&shown, "Clear", is_clear);
    let picture = place(&shown, "PutSvg", |e| matches!(e, RuntimeEvent::Resource(ResourceOp::PutSvg { .. })));
    let frame = place(&shown, "Frame", is_frame);
    assert!(clear < picture && picture < frame, "Clear, the held resources, then the frame: {clear} {picture} {frame}");
    let first = frames(&shown)[0];
    assert_eq!(first.background, NAVY, "the first frame shown is the styled one");
    assert!(shows(first, "New"), "and it is the new page");
    assert_eq!(resources(&shown).iter().filter(|op| matches!(op, ResourceOp::Clear)).count(), 1, "one Clear");
}

#[test]
fn stalled_stylesheet_releases_first_paint_at_deadline() {
    let mut tab = tab();
    let waiting = tab.open_new();
    assert!(frames(&waiting).is_empty() && resources(&waiting).is_empty(), "held while the style sheet is awaited");
    let wake = tab.page.next_wakeup().expect("a wake-up at the first-paint deadline");
    assert!(wake <= FIRST_PAINT_WAIT, "the wait is bounded: {wake:?}");

    // The server never answers. At the deadline the page is shown as far as it got.
    std::thread::sleep(wake + Duration::from_millis(5));
    let late = tab.page.poll(&mut FixedTextMeasurer);
    assert!(place(&late, "Clear", is_clear) < place(&late, "Frame", is_frame), "the resources, then the frame");
    assert_eq!(frames(&late).len(), 1, "one frame at the deadline");
    assert!(shows(frames(&late)[0], "New"), "the tab shows its page without the style sheet");
    assert!(tab.page.is_loading(), "the style sheet is still awaited");
    assert_eq!(tab.page.next_wakeup(), None, "the deadline is spent: it asks for no further wake-ups");

    // When the sheet does come, the page is styled as any late sheet styles it.
    tab.open.send(()).unwrap();
    let styled = tab.pump(Vec::new(), |_, events| events.iter().any(is_frame));
    assert_eq!(frames(&styled).last().unwrap().background, NAVY, "the late sheet still applies");
    assert!(resources(&styled).is_empty(), "nothing was left held back");
}

#[test]
fn the_pages_own_work_leaves_the_first_paint_wait_whole() {
    let mut tab = tab();
    // The parser runs a script for longer than the whole wait before it finds the style sheet.
    let busy = FIRST_PAINT_WAIT.as_millis() + 100;
    let waiting = tab.load(&format!("<script>const t = performance.now(); while (performance.now() - t < {busy});</script>\
        <link rel=stylesheet href=/held.css><p>Busy</p>"));
    assert!(frames(&waiting).is_empty() && resources(&waiting).is_empty(), "held: the time went to the page, not the server");
    assert!(tab.page.next_wakeup().is_some_and(|wake| wake <= FIRST_PAINT_WAIT), "the wait for the server is still to come");

    tab.open.send(()).unwrap();
    let shown = tab.pump(Vec::new(), |_, events| events.iter().any(is_frame));
    let first = frames(&shown)[0];
    assert_eq!(first.background, NAVY, "the first frame shown is the styled one");
    assert!(shows(first, "Busy"));
}

#[test]
fn inline_only_page_paints_immediately_without_delay() {
    let mut tab = tab();
    let events = tab.load(OLD);
    assert!(place(&events, "Clear", is_clear) < place(&events, "Frame", is_frame), "resources reset ahead of the frame");
    let shown = frames(&events);
    assert_eq!(shown.len(), 1, "one frame, in the call that loaded the page");
    assert_eq!(shown[0].background, Color::rgb(0x10, 0x20, 0x30), "styled by its own <style>");
    assert!(shows(shown[0], "Old"));
    assert_eq!(tab.page.next_wakeup(), None, "nothing is waited for");
    assert!(tab.page.poll(&mut FixedTextMeasurer).iter().all(|e| !is_frame(e) && !matches!(e, RuntimeEvent::Resource(_))),
        "nothing was held back for a later turn");
}

#[test]
fn scroll_viewport_to_clamps_and_updates_display_list() {
    let mut tab = tab();
    tab.load("<body style='margin:0'><div style='width:2000px;height:3000px'></div>\
        <script>var doc=[],win=[];document.addEventListener('scroll',()=>doc.push(scrollX+','+scrollY));\
        addEventListener('scroll',()=>win.push(scrollY))</script>");
    let (content, viewport) = (tab.page.paint_tree().content_size, Size::new(800.0, 600.0));
    let end = Point::new(content.width - viewport.width, content.height - viewport.height);
    assert!(end.x >= 1200.0 && end.y >= 2400.0, "the page overflows both ways: {content:?}");

    let scroll = |tab: &mut Tab, x: f32, y: f32| tab.page.scroll_viewport_to(x, y, &mut FixedTextMeasurer);
    // Inside the page: the frame that comes back is scrolled there.
    let events = scroll(&mut tab, 100.0, 500.0);
    assert_eq!(frames(&events).len(), 1, "the scroll paints in the same call");
    assert_eq!(viewport_offset(frames(&events)[0]), Point::new(100.0, 500.0), "the list's viewport scroll");
    assert_eq!(tab.page.paint_tree().viewport_scroll, Point::new(100.0, 500.0), "the session's own");
    // Past the end and before the start it stops at the page's edges.
    let events = scroll(&mut tab, 1.0e9, 1.0e9);
    assert_eq!(viewport_offset(frames(&events)[0]), end, "clamped to the end of the page");
    let events = scroll(&mut tab, -50.0, f32::NAN);
    assert_eq!(viewport_offset(frames(&events)[0]), Point::ZERO, "clamped to the start");
    // Where it already is: no frame and no event.
    assert!(frames(&scroll(&mut tab, 0.0, 0.0)).is_empty(), "an unchanged offset paints nothing");

    let seen = format!("100,500|{},{}|0,0", end.x, end.y);
    assert_eq!(tab.eval("doc.join('|')"), seen, "a scroll event at the document per move");
    assert_eq!(tab.eval("win.length"), "3", "which bubbles to the window");
}

#[test]
fn blocking_head_script_before_stylesheet_keeps_first_paint_held_until_css_arrives() {
    const HEAD_SCRIPT_PAGE: &str = "<!doctype html><html><head><title>HeadScript</title>\
        <script src=/head.js></script><link rel=stylesheet href=/held.css></head>\
        <body><p>Styled</p></body></html>";

    struct TwoGateNetwork {
        mock: MockTransport,
        script_gate: Mutex<mpsc::Receiver<()>>,
        css_gate: Mutex<mpsc::Receiver<()>>,
    }
    impl NetTransport for TwoGateNetwork {
        fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
            match request.url.path() {
                "/head.js" => { let _ = self.script_gate.lock().unwrap().recv_timeout(WAIT); }
                "/held.css" => { let _ = self.css_gate.lock().unwrap().recv_timeout(WAIT); }
                _ => {}
            }
            self.mock.round_trip(request, limits)
        }
    }

    let mut mock = MockTransport::default();
    for (path, mime, body) in [
        ("page", "text/html", HEAD_SCRIPT_PAGE),
        ("head.js", "application/javascript", "window.__headRan = true;"),
        ("held.css", "text/css", "body{background:#000080}"),
    ] {
        let mut response = RawHttpResponse::new(200, body.as_bytes().to_vec());
        response.headers = [("content-type", mime)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        mock.insert("GET", &Url::parse(&format!("{BASE}{path}")).unwrap(), response);
    }
    let (open_script, script_gate) = mpsc::channel();
    let (open_css, css_gate) = mpsc::channel();
    let (woken, wake) = mpsc::channel();
    let config = RuntimeConfig {
        wake: Some(Arc::new(move || { let _ = woken.send(()); })),
        ..RuntimeConfig::default()
    };
    let mut page = PageSession::with_transport(
        Size::new(800.0, 600.0),
        config,
        TwoGateNetwork { mock, script_gate: Mutex::new(script_gate), css_gate: Mutex::new(css_gate) },
    );

    let old = page.handle_command(PageCommand::LoadHtml { base_url: BASE.into(), html: OLD.into() }, &mut FixedTextMeasurer);
    assert!(frames(&old).iter().any(|list| shows(list, "Old")));

    // Navigate: HTML arrives and pauses in `<head>` on `/head.js` before `<link rel=stylesheet>` or `<body>`.
    let mut waiting = page.handle_command(PageCommand::Navigate { url: format!("{BASE}page") }, &mut FixedTextMeasurer);
    let deadline = Instant::now() + WAIT;
    while page.title() != "HeadScript" {
        waiting.extend(page.poll(&mut FixedTextMeasurer));
        if page.title() == "HeadScript" { break; }
        wake.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("document arrived");
    }
    assert!(frames(&waiting).is_empty(), "must not emit blank frame while parser is blocked in <head>");
    assert!(resources(&waiting).is_empty(), "must keep prior page resources while waiting in <head>");

    // Release `/head.js`: parser now parses `<link rel=stylesheet href=/held.css>` and `<body>`.
    open_script.send(()).unwrap();
    let mut after_script = Vec::new();
    while !page.display_list().is_some_and(|list| shows(list, "Styled")) {
        after_script.extend(page.poll(&mut FixedTextMeasurer));
        if page.display_list().is_some_and(|list| shows(list, "Styled")) { break; }
        wake.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("head.js finished");
    }
    assert!(frames(&after_script).is_empty(), "must stay held while <head> stylesheet is still pending");

    // Release `/held.css`: the first emitted frame must be styled.
    open_css.send(()).unwrap();
    let mut shown = Vec::new();
    while !shown.iter().any(is_frame) {
        shown.extend(page.poll(&mut FixedTextMeasurer));
        if shown.iter().any(is_frame) { break; }
        wake.recv_timeout(deadline.saturating_duration_since(Instant::now())).expect("held.css arrived");
    }
    let first = frames(&shown)[0];
    assert_eq!(first.background, NAVY, "first emitted frame must have the stylesheet applied");
    assert!(shows(first, "Styled"));
}
