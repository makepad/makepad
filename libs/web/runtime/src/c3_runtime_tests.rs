#![forbid(unsafe_code)]

use crate::fetch_worker::ResourceKind;
use crate::page::StyleBlocked;
use crate::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

pub(super) fn load(html: &str, files: &[(&str, &str, &[u8])]) -> PageSession {
    let base = Url::parse("https://example.test/").unwrap();
    let mut transport = MockTransport::default();
    for &(path, mime, body) in files {
        let mut response = RawHttpResponse::new(200, body.to_vec());
        response.headers.push(("Content-Type".into(), mime.into()));
        transport.insert("GET", &Url::parse_with_base(path, &base).unwrap(), response);
    }
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), transport);
    page.handle_command(PageCommand::LoadHtml { base_url: base.to_string(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

pub(super) fn settle(page: &mut PageSession) {
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert!(!page.is_loading(), "the document finished loading");
}

pub(super) fn js(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let (ok, value) = events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    }).expect("script evaluation result");
    assert!(ok, "{source}: {value}");
    value
}

#[test]
fn c3_render_expectation_waits_until_the_target_leaves_the_open_stack() {
    let html = r#"<!doctype html><link rel=expect href='#target' blocking=render>
        <script>requestAnimationFrame(() => {document.title = target.textContent.trim()})</script>
        <div id=target>part<script src=first.js></script>two</div>
        <script src=second.js></script><div id=end></div>"#;
    let mut page = load(html, &[("first.js", "text/javascript", b""), ("second.js", "text/javascript", b"")]);
    let first = page.worker.recv_timeout(Duration::from_secs(2)).expect("first script");
    page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "", "the target is still being parsed");
    page.turn(Some(first), true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title + ':' + typeof end"), "parttwo:undefined");
    settle(&mut page);
    assert_eq!(js(&mut page, "end.id"), "end");
}

#[test]
fn c3_resource_wake_releases_the_first_visible_frame_with_its_callbacks() {
    let html = r#"<!doctype html><link rel=expect href='#target' blocking=render>
        <script>requestAnimationFrame(() => {document.title = String(!!document.getElementById('end'))})</script>
        <div id=target><script src=first.js></script></div>
        <script src=second.js></script><div id=end></div>"#;
    let mut page = load(html, &[("first.js", "text/javascript", b""), ("second.js", "text/javascript", b"")]);
    let first = page.worker.recv_timeout(Duration::from_secs(2)).expect("first script");
    page.turn(Some(first), false, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "false");
    settle(&mut page);
    assert_eq!(js(&mut page, "end.id"), "end");
}

#[test]
fn c3_idle_drain_renders_an_unblocked_document_before_resuming_the_parser() {
    let html = r#"<!doctype html><link rel=expect href='#target' blocking=render>
        <script>requestAnimationFrame(() => {document.title = target.textContent + ':' + typeof after})</script>
        <div id=target>one<script src=first.js></script>two</div>
        <script src=second.js></script><div id=after></div>"#;
    let mut page = load(html, &[("first.js", "text/javascript", b""), ("second.js", "text/javascript", b"")]);
    settle(&mut page);
    assert_eq!(js(&mut page, "document.title + ':' + after.id"), "onetwo:undefined:after");
}

#[test]
fn c3_inserted_anchor_releases_rendering_before_a_written_script_resumes() {
    let mut page = load(r#"<!doctype html><link rel=expect href='#target' blocking=render>
        <body><script>
        requestAnimationFrame(() => {document.title = String(!!document.getElementById('later'))});
        const anchor = document.createElement('a');
        anchor.name = 'target';
        document.body.append(anchor);
        document.write('<script src="/slow.js"><\/script>');
        </script><p id=later>next</p>"#, &[("slow.js", "text/javascript", b"")]);
    let script = page.worker.recv_timeout(Duration::from_secs(2)).expect("script");
    assert!(page.has_pending_raf(), "the inserted anchor has satisfied the expectation");
    page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "false");
    page.turn(Some(script), false, &mut FixedTextMeasurer);
    settle(&mut page);
}

#[test]
fn c3_fragment_expectation_resolves_relative_to_the_document_base() {
    let mut page = load(r#"<!doctype html><base href="/other">
        <link rel=expect href='#later' blocking=render>
        <script>requestAnimationFrame(() => {document.title = String(!!document.getElementById('later'))})</script>
        <body><p>first</p><script>document.write('<script src="/slow.js"><\/script>')</script>
        <p id=later>next</p>"#, &[("slow.js", "text/javascript", b"")]);
    let script = page.worker.recv_timeout(Duration::from_secs(2)).expect("script");
    page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "false");
    page.turn(Some(script), false, &mut FixedTextMeasurer);
    settle(&mut page);
}

#[test]
fn c3_render_expectation_can_be_canceled_but_not_started_in_the_body() {
    let html = r#"<!doctype html><link id=cancel rel=expect href='#never' blocking=render>
        <link id=late rel=expect href='#never'>
        <body><script>
        cancel.blocking = ''; late.blocking = 'render';
        requestAnimationFrame(() => {document.title = document.readyState})
        </script><script src=wait.js></script>"#;
    let mut page = load(html, &[("wait.js", "text/javascript", b"")]);
    let script = page.worker.recv_timeout(Duration::from_secs(2)).expect("script");
    page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "loading");
    page.turn(Some(script), false, &mut FixedTextMeasurer);
    settle(&mut page);
}

#[test]
fn c3_render_blocking_async_script_holds_callbacks_until_execution() {
    let mut page = load(r#"<!doctype html><script async blocking=render src=wait.js></script>
        <body><script>requestAnimationFrame(() => {document.title = String(window.ran)})</script>"#,
        &[("wait.js", "text/javascript", b"window.ran = true")]);
    let script = page.worker.recv_timeout(Duration::from_secs(2)).expect("script");
    page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "");
    page.turn(Some(script), true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "true");
}

#[test]
fn c3_sync_head_script_stays_blocking_when_an_observer_inserts_a_body() {
    let mut page = load(r#"<!doctype html><script>
        const observer = new MutationObserver(() => {
            const script = document.getElementById('wait');
            if (!script) return;
            observer.disconnect();
            script.blocking = '';
            document.body = document.createElement('body');
            requestAnimationFrame(() => {document.title = String(window.ran)});
        });
        observer.observe(document.head, {childList:true});
        </script><script id=wait src=wait.js blocking=render></script>"#,
        &[("wait.js", "text/javascript", b"window.ran = true")]);
    let script = page.worker.recv_timeout(Duration::from_secs(2)).expect("script");
    page.tick(true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "String(!!document.body) + ':' + document.title"), "true:");
    page.turn(Some(script), true, &mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "document.title"), "true");
}

#[test]
fn c3_parser_script_owns_its_cleanup_microtasks_only() {
    let mut page = load(r#"<!doctype html><script id=first>
        const log = [];
        Promise.resolve().then(() => log.push(document.currentScript?.id));
        document.addEventListener('DOMContentLoaded', () => log.push(document.currentScript === null));
        </script><script id=next>log.push(document.currentScript.id)</script>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "log.join()"), "first,next,true");
}

#[test]
fn c3_dynamic_markup_is_forbidden_only_while_the_parser_constructs_an_element() {
    let mut page = load(r#"<!doctype html><body><script>
        const log = [];
        customElements.define('x-probe', class extends HTMLElement {
            constructor() {
                super();
                try { document.open(); log.push('opened'); } catch (e) { log.push(e.name); }
            }
        });
        document.createElement('x-probe');
        document.write('<x-probe></x-probe>');
        log.push('returned');
        </script><p>end</p>"#, &[]);
    settle(&mut page);
    assert_eq!(js(&mut page, "log.concat(document.querySelector('p').textContent).join()"), "opened,InvalidStateError,returned,end");
}

#[test]
fn c3_parser_waits_for_style_import_before_inline_script() {
    let html = "<!doctype html><style>@import url(a.css);</style><i id=t></i>\
        <script>document.title=getComputedStyle(t).getPropertyValue('--x') || 'absent'</script>";
    let mut page = load(html, &[("a.css", "text/css", b"#t{--x:1}")]);
    assert!(matches!(page.host.page.style_blocked, Some(StyleBlocked::Inline(_))));
    settle(&mut page);
    assert_eq!(js(&mut page, "document.title"), "1");
    assert_eq!(page.host.page.style_blocked, None);

    let mut missing = load(html, &[]);
    settle(&mut missing);
    assert_eq!(js(&mut missing, "document.title"), "absent", "a failed import also releases the parser");
}

#[test]
fn c3_external_script_runs_after_pending_link_sheet() {
    let mut page = load("<!doctype html><link rel=stylesheet href=a.css><script src=s.js></script>",
        &[("a.css", "text/css", b":root{--x:1}"), ("s.js", "text/javascript",
          b"document.title=getComputedStyle(document.documentElement).getPropertyValue('--x')")]);
    // Deliver the script response first, independent of fetch-worker scheduling.
    let mut script = None;
    let mut sheet = None;
    while script.is_none() || sheet.is_none() {
        let done = page.worker.recv_timeout(Duration::from_secs(2)).expect("both resources requested");
        match done.kind {
            ResourceKind::Script { .. } => script = Some(done),
            ResourceKind::Stylesheet { .. } => sheet = Some(done),
            _ => {}
        }
    }
    page.turn(script, false, &mut FixedTextMeasurer);
    assert!(matches!(page.host.page.style_blocked, Some(StyleBlocked::External(_))));
    page.turn(sheet, false, &mut FixedTextMeasurer);
    settle(&mut page);
    assert_eq!(js(&mut page, "document.title"), "1");
}

#[test]
fn c3_print_and_script_inserted_sheets_do_not_block() {
    let mut page = load(r#"<!doctype html><link id=p rel=stylesheet media=print href=a.css>
        <script>const link = document.createElement('link'); link.rel='stylesheet'; link.href='b.css';
        document.head.appendChild(link)</script><div id=t></div>
        <script>window.seen=getComputedStyle(t).getPropertyValue('--y')</script>"#,
        &[("a.css", "text/css", b"div{--y:print}"), ("b.css", "text/css", b"div{--y:dynamic}")]);
    let print = page.host.page.dom.get_element_by_id(page.host.page.doc, "p").unwrap();
    assert!(!page.host.page.parser_sheets.contains(&print));
    assert_eq!(page.host.page.style_blocked, None);
    assert_eq!(js(&mut page, "window.seen"), "");
    settle(&mut page);
    assert_eq!(js(&mut page, "getComputedStyle(t).getPropertyValue('--y')"), "dynamic");
}

#[test]
fn c3_stop_clears_style_blocked_script() {
    let mut page = load("<!doctype html><link rel=stylesheet href=a.css><script>window.ran=true</script>",
        &[("a.css", "text/css", b"")]);
    assert!(matches!(page.host.page.style_blocked, Some(StyleBlocked::Inline(_))));
    js(&mut page, "window.stop()");
    assert_eq!(page.host.page.style_blocked, None);
    assert!(page.host.page.parser_sheets.is_empty());
    page.poll(&mut FixedTextMeasurer);
    assert_eq!(js(&mut page, "typeof window.ran"), "undefined");
}

#[test]
fn c3_style_and_link_media_reflect_and_restyle() {
    let mut page = load("<!doctype html><style id=s media=print>#t{width:7px}</style><link id=l><div id=t></div>", &[]);
    assert_eq!(js(&mut page, "[s.media,l.media].join('|')"), "print|");
    assert_ne!(js(&mut page, "getComputedStyle(t).width"), "7px");
    assert_eq!(js(&mut page, "s.media='all'; l.media='print'; l.setAttribute('media',l.media+''); \
        [s.getAttribute('media'),getComputedStyle(t).width,l.getAttribute('media'),l.media].join('|')"), "all|7px|print|print");
}

#[test]
fn c3_font_load_restyles_ex_units() {
    let font = crate::font_unit_metrics::tests::test_font();
    let mut page = load(r#"<!doctype html><style>@font-face{font-family:F;src:url(face.ttf)}</style>
        <div id=t style="font:80px F;width:10ex"></div>"#, &[("face.ttf", "font/ttf", &font)]);
    assert_eq!(js(&mut page, "getComputedStyle(t).width"), "400px");
    settle(&mut page);
    assert_eq!(js(&mut page, "getComputedStyle(t).width"), "100px");
}

#[test]
fn c3_font_size_adjust_reads_the_loaded_face() {
    let font = crate::font_unit_metrics::tests::test_font();
    let mut page = load(r#"<!doctype html><style>@font-face{font-family:F;src:url(face.ttf)}</style>
        <div id=t style="font:80px F;font-size-adjust:from-font"></div>"#, &[("face.ttf", "font/ttf", &font)]);
    settle(&mut page);
    assert_eq!(js(&mut page, "getComputedStyle(t).fontSizeAdjust"), "0.125");
}
