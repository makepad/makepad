//! Wave 8 conformance and interactive responsiveness regression tests.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    DisplayItem, DisplayList, FixedTextMeasurer, FontMetrics, FontSpec, FormControlKind,
    PageCommand, PageEvent, Size, TextMeasurer, WebInputEvent,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn session_at(url: &str, html: &str) -> PageSession {
    let mut page = PageSession::with_transport(
        Size::new(800.0, 600.0),
        RuntimeConfig::default(),
        MockTransport::default(),
    );
    page.handle_command(
        PageCommand::LoadHtml { base_url: url.into(), html: html.into() },
        &mut FixedTextMeasurer,
    );
    page
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(
        PageCommand::EvalJs { id: 1, source: source.into() },
        &mut FixedTextMeasurer,
    );
    events
        .into_iter()
        .find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            RuntimeEvent::Page(PageEvent::EvalResult { ok: false, value, .. }) => {
                panic!("JS threw: {value}\nsource:\n{source}")
            }
            _ => None,
        })
        .expect("EvalResult")
}

fn frame_count(events: &[RuntimeEvent]) -> usize {
    events.iter().filter(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))).count()
}

fn last_frame(events: &[RuntimeEvent]) -> Option<&DisplayList> {
    events.iter().rev().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::Frame(list)) => Some(list),
        _ => None,
    })
}

struct CountingMeasurer {
    calls: AtomicUsize,
}

impl CountingMeasurer {
    fn new() -> Self { Self { calls: AtomicUsize::new(0) } }
    fn reset(&self) { self.calls.store(0, Ordering::SeqCst); }
    fn count(&self) -> usize { self.calls.load(Ordering::SeqCst) }
}

impl TextMeasurer for CountingMeasurer {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        self.calls.fetch_add(1, Ordering::SeqCst);
        FixedTextMeasurer.measure_width(font, text)
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        self.calls.fetch_add(1, Ordering::SeqCst);
        FixedTextMeasurer.font_metrics(font)
    }
}

#[test]
fn net_wave1_dangling_markup_and_fetch_later_secure_context() {
    let mut insecure = session_at("http://example.test/page", "<!doctype html><body></body>");
    assert_eq!(eval(&mut insecure, "typeof fetchLater + ',' + typeof FetchLaterResult"), "undefined,undefined");

    let mut secure = session_at("https://example.test/page", "<!doctype html><body></body>");
    assert_eq!(eval(&mut secure, "typeof fetchLater + ',' + typeof FetchLaterResult"), "function,function");
    assert_eq!(
        eval(&mut secure, "var out='pending'; fetch('https://example.test/a<\\nb').then(()=>out='ok', e=>out=e.name); out"),
        "pending"
    );
    secure.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut secure, "out"), "TypeError");
}

#[test]
fn writable_stream_and_pipe_to_and_through() {
    let mut page = session_at("https://example.test/", "<!doctype html><body></body>");
    eval(
        &mut page,
        r#"
        window.out = [];
        const rs = new ReadableStream({
            start(c) { c.enqueue('a'); c.enqueue('b'); c.close(); }
        });
        const ws = new WritableStream({
            write(chunk) { window.out.push(chunk); },
            close() { window.out.push('END'); }
        });
        rs.pipeTo(ws).then(() => { window.done = true; });
        "#,
    );
    page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "window.done + ':' + window.out.join(',')"), "true:a,b,END");
}

#[test]
fn cssom_backdrop_sibling_index_auto_margin_and_transform_rounding() {
    let html = r#"<!doctype html>
    <style>
      dialog { color: rgb(10, 20, 30); }
      dialog::backdrop { opacity: 0.5; }
      #box { width: 100px; height: 40px; margin: 0 auto; }
      #rot { width: 50px; height: 50px; transform: rotate(90deg); }
      @keyframes k { from { width: calc(sibling-index() * 20px); } to { width: calc(sibling-index() * 20px); } }
      .item { animation: k 1s linear paused; }
    </style>
    <body style="margin:0;width:400px">
      <dialog id="d"></dialog>
      <div id="box"></div>
      <div id="rot"></div>
      <div><div class="item"></div><div class="item" id="second"></div></div>
    </body>"#;
    let mut page = session_at("https://example.test/", html);
    assert_eq!(eval(&mut page, "getComputedStyle(d, '::backdrop').position"), "fixed");
    assert_eq!(eval(&mut page, "getComputedStyle(d, '::backdrop').color"), "rgb(10, 20, 30)");
    assert_eq!(eval(&mut page, "getComputedStyle(d, '::backdrop').opacity"), "0.5");
    assert_eq!(eval(&mut page, "getComputedStyle(box).marginLeft"), "150px");
    assert_eq!(eval(&mut page, "getComputedStyle(rot).transform"), "matrix(0, 1, -1, 0, 0, 0)");
    assert_eq!(eval(&mut page, "getComputedStyle(second).width"), "40px");
    assert_eq!(
        eval(&mut page, "var el=document.createElement('div'); el.style.transform='translateX(10px)'; el.style.transform"),
        "translateX(10px)"
    );
}

#[test]
fn structured_button_lays_out_children_and_grid() {
    let html = r#"<!doctype html>
    <body style="margin:0">
      <button id="b" style="display:grid;grid-template-columns:40px 60px;padding:0;border:0">
        <span id="c1">A</span><span id="c2">B</span>
      </button>
    </body>"#;
    let mut page = session_at("https://example.test/", html);
    assert_eq!(eval(&mut page, "c1.getBoundingClientRect().width + ',' + c2.getBoundingClientRect().width"), "40,60");
    assert_eq!(eval(&mut page, "c2.getBoundingClientRect().left - c1.getBoundingClientRect().left"), "40");
}

#[test]
fn inline_icons_in_buttons_have_boxes_and_leave_the_button_clickable() {
    let html = r#"<!doctype html><style>
        button { display: block; width: 40px; height: 40px; border: 0; padding: 0 }
        svg { width: 24px; height: 24px; padding: 8px; pointer-events: none }
    </style>
    <button id="play"><svg id="icon" viewBox="0 0 16 16"><path d="M3 2L14 8L3 14Z"/></svg></button>
    <button><span><svg id="nested" viewBox="0 0 16 16"><rect width="8" height="8"/></svg></span></button>"#;
    let mut page = session_at("https://example.test/", html);
    for id in ["icon", "nested"] {
        assert_eq!(eval(&mut page, &format!(
            "var r = document.getElementById('{id}').getBoundingClientRect(); r.width + ',' + r.height"
        )), "40,40");
    }
    assert_eq!(eval(&mut page,
        "var p = play.getBoundingClientRect(); document.elementFromPoint(p.x + 20, p.y + 20).id"
    ), "play");
}

#[test]
fn dom_events_touch_gamepad_offset_xy_and_coarsened_timestamps() {
    let html = r#"<!doctype html>
    <body style="margin:0">
      <div id="t" style="margin-left:30px;margin-top:20px;width:100px;height:80px"></div>
    </body>"#;
    let mut page = session_at("https://example.test/", html);
    assert_eq!(
        eval(&mut page, "new TouchEvent('touchstart').cancelable + ',' + new GamepadEvent('gamepadconnected', {cancelable:true}).cancelable"),
        "false,true"
    );
    assert_eq!(
        eval(&mut page, r#"
            var inside = '';
            t.addEventListener('click', e => { inside = e.offsetX + ',' + e.offsetY; });
            var ev = new MouseEvent('click', { clientX: 55, clientY: 45 });
            t.dispatchEvent(ev);
            inside + '|' + ev.offsetX + ',' + ev.offsetY
        "#),
        "25,25|55,45"
    );
    // performance.now() and Event.timeStamp share the coarsened 5us HR-Time clock.
    assert_eq!(
        eval(&mut page, "var a=performance.now(), b=new Event('x').timeStamp, c=performance.now(); (b>=a && c>=b) ? 'ok' : 'bad'"),
        "ok"
    );
}

#[test]
fn post_message_runs_microtasks_between_listeners() {
    let mut page = session_at("https://example.test/", "<!doctype html><body></body>");
    eval(
        &mut page,
        r#"
        window.log = [];
        window.addEventListener('message', () => {
            log.push('L1');
            Promise.resolve().then(() => log.push('M1'));
        });
        window.addEventListener('message', () => {
            log.push('L2');
            Promise.resolve().then(() => log.push('M2'));
        });
        window.postMessage('hi', '*');
        "#,
    );
    page.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "log.join(',')"), "L1,M1,L2,M2");
}

#[test]
fn typing_and_caret_moves_avoid_full_relayout_and_suppress_duplicate_frames() {
    let mut items = String::from(
        "<!doctype html><style>button:hover{background:#eee} input:focus{border-color:#06f}</style><body style='margin:0'>\
         <input id='inp' type='text' style='width:200px;height:24px'>",
    );
    for i in 0..120 {
        items.push_str(&format!("<p>paragraph number {i} with sample text</p>"));
    }
    items.push_str("</body>");
    let mut page = PageSession::with_transport(
        Size::new(800.0, 600.0),
        RuntimeConfig::default(),
        MockTransport::default(),
    );
    let mut measurer = CountingMeasurer::new();
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: items },
        &mut measurer,
    );
    assert!(measurer.count() > 50, "initial layout measures the document");

    // Click to focus the input (triggers :focus restyle once).
    page.handle_command(
        PageCommand::Input(WebInputEvent::MouseDown { x: 40.0, y: 12.0, button: 0, clicks: 1 }),
        &mut measurer,
    );
    page.handle_command(
        PageCommand::Input(WebInputEvent::MouseUp { x: 40.0, y: 12.0, button: 0 }),
        &mut measurer,
    );

    // Typing characters into the focused input patches PaintNode::content in place: ZERO relayout!
    measurer.reset();
    let mut last_events = Vec::new();
    for ch in ["h", "e", "l", "l", "o"] {
        last_events = page.handle_command(
            PageCommand::Input(WebInputEvent::TextInput { text: ch.into() }),
            &mut measurer,
        );
        assert_eq!(frame_count(&last_events), 1, "typing emits one updated frame");
    }
    assert_eq!(measurer.count(), 0, "typing must not trigger full-document relayout");
    let list = last_frame(&last_events).expect("frame after typing");
    let found = list.items.iter().find_map(|item| match item {
        DisplayItem::FormControl(c) => match &c.kind {
            FormControlKind::TextInput { value, caret, focused, .. } => Some((value.clone(), *caret, *focused)),
            _ => None,
        },
        _ => None,
    });
    assert_eq!(found, Some(("hello".to_string(), 5, true)));

    // Caret movement also patches in place with ZERO relayout.
    measurer.reset();
    let left_events = page.handle_command(
        PageCommand::Input(WebInputEvent::KeyDown {
            key: "ArrowLeft".into(), code: "ArrowLeft".into(),
            shift: false, ctrl: false, alt: false, meta: false,
        }),
        &mut measurer,
    );
    assert_eq!(measurer.count(), 0, "caret movement must not trigger full-document relayout");
    assert_eq!(frame_count(&left_events), 1);

    // Moving the mouse over non-hover elements with no JS mouse listeners emits ZERO frames
    // and allocates ZERO JS event objects.
    measurer.reset();
    let before_objs = page.js_heap_stats().map(|s| s.objects).unwrap_or(0);
    for step in 0..20 {
        let ev = page.handle_command(
            PageCommand::Input(WebInputEvent::MouseMove { x: 20.0 + step as f32 * 2.0, y: 120.0 }),
            &mut measurer,
        );
        assert_eq!(frame_count(&ev), 0, "visually unchanged hover/mousemove must not emit Frame");
    }
    let after_objs = page.js_heap_stats().map(|s| s.objects).unwrap_or(0);
    assert_eq!(after_objs, before_objs, "listener-free mousemove must not allocate JS Event objects");
}
