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
