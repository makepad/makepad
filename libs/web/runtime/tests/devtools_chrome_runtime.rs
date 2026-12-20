//! The runtime side of the browser's DevTools, as its panels use it: the highlight boxes
//! of the element under the pointer, matched rules and live inline style edits, the
//! console's `$0`, the network log, sources and storage, and the performance profiler.
#![forbid(unsafe_code)]

use makepad_web_css::RuleOriginKind;
use makepad_web_net::{HttpProtocol, MockTransport, NetError, NetLimits, NetTiming, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_runtime::{
    DevToolsNetState, DevToolsResourceCategory, DevToolsSourceKind, DevToolsStorageKind, PageSession, RuntimeConfig, RuntimeEvent,
};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Point, Rect, Size};
use std::sync::Arc;
use std::time::{Duration, Instant};

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);

/// The site: a mock that answers as if over HTTP/2 with fixed phase times.
struct Site(Arc<MockTransport>);

impl NetTransport for Site {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(request, limits)
    }
    fn round_trip_timed(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<(RawHttpResponse, NetTiming), NetError> {
        let response = self.0.round_trip(request, limits)?;
        let timing = NetTiming { dns_us: 11, tcp_us: 22, tls_us: 33, ttfb_us: 44, download_us: 55, total_us: 165,
            conn_id: 1, tls_version: 0x0304, tls_cipher: 0x1301,
            protocol: HttpProtocol::Http2, transfer_bytes: response.body.len(), ..NetTiming::default() };
        Ok((response, timing))
    }
}

struct Tab {
    page: PageSession,
    /// Every event the page sent that was not an eval result.
    events: Vec<RuntimeEvent>,
}

/// A tab whose site answers `routes` as `(path, content type, body)`; `html` is loaded
/// from `BASE` once `before` has had the new session.
fn tab_with(routes: &[(&str, &str, &str)], html: &str, before: impl FnOnce(&mut PageSession)) -> Tab {
    let mut mock = MockTransport::default();
    for &(path, content_type, body) in routes {
        let url = Url::parse_with_base(path, &Url::parse(BASE).unwrap()).unwrap();
        let mut response = RawHttpResponse::new(200, body.as_bytes());
        response.headers = vec![("Content-Type".into(), content_type.into()), ("X-Test".into(), "yes".into())];
        mock.insert("GET", &url, response);
    }
    let page = PageSession::with_transport(Size::new(800., 400.), RuntimeConfig::default(), Site(Arc::new(mock)));
    let mut tab = Tab { page, events: Vec::new() };
    before(&mut tab.page);
    tab.command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() });
    tab.idle();
    tab
}

fn tab(routes: &[(&str, &str, &str)], html: &str) -> Tab {
    tab_with(routes, html, |_| {})
}

impl Tab {
    fn take(&mut self, events: Vec<RuntimeEvent>) -> Option<String> {
        let mut result = None;
        for event in events {
            match event {
                RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                    assert!(ok, "eval threw {value}");
                    result = Some(value);
                }
                other => self.events.push(other),
            }
        }
        result
    }
    fn command(&mut self, command: PageCommand) -> Option<String> {
        let events = self.page.handle_command(command, &mut FixedTextMeasurer);
        self.take(events)
    }
    fn eval(&mut self, source: &str) -> String {
        self.command(PageCommand::EvalJs { id: 1, source: source.into() }).expect("an eval result")
    }
    fn idle(&mut self) {
        let events = self.page.poll_until_idle(&mut FixedTextMeasurer, WAIT);
        self.take(events);
    }
    /// Polls until `ready` holds for the page.
    fn until(&mut self, what: &str, ready: impl Fn(&mut Tab) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !ready(self) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.idle();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn navigate(&mut self, path: &str) {
        self.command(PageCommand::Navigate { url: format!("{BASE}{path}") });
        self.idle();
    }
    /// The DevTools id of the element with `id`, in any frame.
    fn node(&self, id: &str) -> Option<u32> {
        self.page.devtools_dom_snapshot(500).nodes.iter().find(|n| n.id_attr == id).map(|n| n.node_id)
    }
    fn frames_sent(&self) -> usize {
        self.events.iter().filter(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)))).count()
    }
}

#[track_caller]
fn assert_rect(what: &str, got: Rect, x: f32, y: f32, width: f32, height: f32) {
    let near = |a: f32, b: f32| (a - b).abs() < 0.01;
    assert!(near(got.x, x) && near(got.y, y) && near(got.width, width) && near(got.height, height),
        "{what}: {got:?} is not ({x}, {y}, {width}, {height})");
}

#[test]
fn devtools_hit_test_returns_viewport_boxes_across_scroll_and_iframe() {
    let frame = "<!doctype html><style>body{margin:0}#in{margin:7px;border:2px solid green;padding:3px;width:50px;height:20px}</style><div id=in></div>";
    let mut tab = tab(&[("frame.html", "text/html", frame)], r#"<!doctype html><style>
        body{margin:0} #spacer{height:300px}
        #box{margin:10px 20px;border:5px solid red;padding:15px;width:100px;height:40px}
        iframe{position:absolute;left:300px;top:150px;width:200px;height:150px;border:4px solid blue;padding:6px}
        </style><div id=spacer></div><div id=box></div><iframe src="frame.html"></iframe><div style="height:2000px"></div>"#);
    tab.until("the frame's document", |tab| tab.node("in").is_some());
    let events = tab.page.scroll_viewport_to(0., 100., &mut FixedTextMeasurer);
    tab.take(events);

    // The top-level box sits at document y 310; the viewport is scrolled by 100.
    let hit = tab.page.devtools_hit_test(Point::new(60., 230.)).expect("an element under the point");
    assert_eq!((hit.node_id, hit.tag.as_str(), hit.id_attr.as_str()), (tab.node("box").unwrap(), "div", "box"));
    assert_rect("margin box", hit.margin_box, 0., 200., 180., 100.);
    assert_rect("border box", hit.border_box, 20., 210., 140., 80.);
    assert_rect("padding box", hit.padding_box, 25., 215., 130., 70.);
    assert_rect("content box", hit.content_box, 40., 230., 100., 40.);
    assert_eq!((hit.margin.top, hit.margin.left, hit.border.top, hit.padding.left), (10., 20., 5., 15.));
    assert_eq!(tab.page.devtools_highlight_geometry(hit.node_id), Some(hit), "a node's geometry is what the hit test gave");

    // The frame's viewport starts at its content box: (300 + 4 + 6, 150 - 100 + 4 + 6).
    let inner = tab.page.devtools_hit_test(Point::new(330., 80.)).expect("an element inside the frame");
    assert_eq!((inner.node_id, inner.id_attr.as_str()), (tab.node("in").unwrap(), "in"));
    assert_rect("frame margin box", inner.margin_box, 310., 60., 74., 44.);
    assert_rect("frame border box", inner.border_box, 317., 67., 60., 30.);
    assert_rect("frame padding box", inner.padding_box, 319., 69., 56., 26.);
    assert_rect("frame content box", inner.content_box, 322., 72., 50., 20.);

    assert_eq!(tab.page.devtools_highlight_geometry(0), None, "no node 0");
    assert_eq!(tab.eval("document.querySelectorAll(':hover').length"), "0", "the hit test hovers nothing");
}

#[test]
fn devtools_matched_rules_and_live_inline_style_mutation() {
    let mut tab = tab(&[("site.css", "text/css", ".card { margin-left: 4px }")], r#"<!doctype html>
        <style>#hero { width: 100px; color: red } .card { width: 50px; color: blue; height: 30px } div { color: green }</style>
        <link rel=stylesheet href="site.css">
        <div id=hero class=card style="color: black">x</div>"#);
    let hero = tab.node("hero").unwrap();
    let matched = tab.page.devtools_matched_rules(hero);
    assert_eq!(matched.inline_attr, "color: black");
    assert_eq!(matched.inline_decls.len(), 1);
    assert_eq!((matched.inline_decls[0].name.as_str(), matched.inline_decls[0].overridden), ("color", false));

    let style_tag = RuleOriginKind::InlineStyleTag(1);
    let find = |selector: &str, origin: &RuleOriginKind| {
        let rules = &matched.rules;
        rules.iter().position(|r| r.selector == selector && r.origin == *origin).unwrap_or_else(|| panic!("no rule {selector} in {rules:#?}"))
    };
    let overridden = |rule: usize, name: &str| {
        let decls = &matched.rules[rule].declarations;
        decls.iter().find(|d| d.name == name).unwrap_or_else(|| panic!("no {name} in {decls:?}")).overridden
    };
    let (by_id, linked) = (find("#hero", &style_tag), find(".card", &RuleOriginKind::ExternalStylesheet(format!("{BASE}site.css"))));
    let (by_class, by_tag) = (find(".card", &style_tag), find("div", &style_tag));
    assert_eq!(by_id, 0, "the id rule has the highest precedence");
    assert!(linked < by_class && by_class < by_tag, "later sheets, then specificity: {linked} {by_class} {by_tag}");
    assert_eq!(matched.rules[by_id].specificity, (1, 0, 0));
    assert_eq!(matched.rules[by_class].specificity, (0, 1, 0));
    assert_eq!((overridden(by_id, "width"), overridden(by_id, "color")), (false, true), "inline color beats the id rule's");
    assert_eq!((overridden(by_class, "width"), overridden(by_class, "height")), (true, false));
    assert!(!overridden(linked, "margin-left") && overridden(by_tag, "color"));
    let last = matched.rules.last().unwrap();
    assert_eq!(last.origin, RuleOriginKind::UserAgent, "user-agent rules come last");
    assert!(by_tag < matched.rules.len() - 1);

    let frames = tab.frames_sent();
    let events = tab.page.devtools_set_inline_style_attr(hero, "width: 240px; padding: 12px", &mut FixedTextMeasurer);
    tab.take(events);
    assert_eq!(tab.frames_sent(), frames + 1, "the edit paints in the same turn");
    assert_eq!(tab.eval("hero.getAttribute('style')"), "width: 240px; padding: 12px");
    let boxes = tab.page.devtools_node_styles(hero).1.expect("the element's box");
    assert_eq!((boxes.content_box.width, boxes.border_box.width, boxes.padding.left), (240., 264., 12.));
    let matched = tab.page.devtools_matched_rules(hero);
    assert_eq!(matched.inline_attr, "width: 240px; padding: 12px");
    assert!(matched.rules[0].declarations.iter().all(|d| d.name != "width" || d.overridden), "inline width now wins");

    let events = tab.page.devtools_set_inline_style_attr(hero, "  ", &mut FixedTextMeasurer);
    tab.take(events);
    assert_eq!(tab.eval("hero.hasAttribute('style')"), "false", "an empty text removes the attribute");
    assert_eq!(tab.page.devtools_node_styles(hero).1.unwrap().content_box.width, 100.);
    assert!(tab.page.devtools_set_inline_style_attr(0, "color: red", &mut FixedTextMeasurer).is_empty(), "no node 0");
}

#[test]
fn devtools_console_dollar_zero_tracks_selected_node() {
    let mut tab = tab(&[], "<!doctype html><div id=hero></div><p id=other></p>");
    assert_eq!(tab.eval("typeof $0"), "undefined", "nothing is inspected yet");
    let (hero, other) = (tab.node("hero").unwrap(), tab.node("other").unwrap());
    tab.page.devtools_set_inspected_node(Some(hero));
    assert_eq!(tab.page.devtools_inspected_node(), Some(hero));
    assert_eq!(tab.eval("$0.id"), "hero");
    assert_eq!(tab.eval("$0.dataset.ok = '1'; hero.dataset.ok"), "1", "$0 is the page's own element");
    assert_eq!(tab.eval("Object.keys(window).includes('$0')"), "false", "$0 is not enumerable");

    tab.page.devtools_set_inspected_node(Some(other));
    assert_eq!(tab.eval("$0.id"), "other");
    assert_eq!(tab.eval("6 * 7"), "42");
    assert_eq!(tab.eval("$_ + 1"), "43", "$_ is the last result");

    tab.eval("other.remove(); 0");
    assert_eq!(tab.page.devtools_inspected_node(), None, "a detached node is no longer inspected");
    assert_eq!(tab.eval("typeof $0"), "undefined");
    tab.page.devtools_set_inspected_node(Some(hero));
    assert_eq!(tab.eval("$0 === hero"), "true");
    tab.page.devtools_set_inspected_node(None);
    assert_eq!(tab.eval("typeof $0"), "undefined");
}

#[test]
fn devtools_network_log_records_headers_timing_preview_and_preserve() {
    let big = "a".repeat(70_000);
    let routes = [("site.css", "text/css", "p { color: red }"), ("app.js", "text/javascript", "window.app = 1;"),
        ("big.txt", "text/plain", big.as_str()), ("second.html", "text/html", "<!doctype html><script src=app.js></script>two"),
        ("third.html", "text/html", "<!doctype html>three")];
    let mut tab = tab(&routes, "<!doctype html><link rel=stylesheet href=site.css><script src=app.js></script><p>one");
    let revision = tab.page.devtools_network_revision();
    let entries = tab.page.devtools_network_entries();
    let css = entries.iter().find(|e| e.url.ends_with("site.css")).expect("the style sheet's entry");
    assert_eq!((css.state, css.category, css.resource_kind.as_str()), (DevToolsNetState::Finished, DevToolsResourceCategory::Css, "stylesheet"));
    assert_eq!((css.method.as_str(), css.status, css.mime.as_str()), ("GET", Some(200), "text/css"));
    assert_eq!((css.protocol, css.timing.protocol, css.timing.dns_us, css.timing.ttfb_us), (HttpProtocol::Http2, HttpProtocol::Http2, 11, 44));
    assert_eq!((css.decoded_bytes, css.transfer_bytes, css.redirect_count), (16, 16, 0));
    assert!(css.request_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent")), "{:?}", css.request_headers);
    assert!(css.response_headers.iter().any(|(k, v)| k == "X-Test" && v == "yes"), "{:?}", css.response_headers);
    assert_eq!((css.response_preview.as_deref(), css.preview_truncated, css.error.as_deref()), (Some("p { color: red }"), false, None));
    assert!(css.start_offset_ms >= 0.0 && css.duration_ms >= 0.0);
    let js = entries.iter().find(|e| e.url.ends_with("app.js")).expect("the script's entry");
    assert_eq!(js.category, DevToolsResourceCategory::Js);
    assert_eq!(tab.page.devtools_network_entry(js.id).map(|e| e.url.as_str()), Some(js.url.as_str()));
    assert!(tab.page.devtools_network_entry(u64::MAX).is_none());
    let first_nav = css.nav_id;

    // A text answer past the preview bound is cut there and says so; a missing one fails.
    tab.eval("fetch('big.txt').then(r => r.text()).then(t => { window.got = t.length }); fetch('gone.txt').catch(() => { window.failed = true }); 0");
    tab.until("the two fetches", |tab| tab.eval("window.got === 70000 && window.failed === true") == "true");
    assert!(tab.page.devtools_network_revision() > revision);
    let entries = tab.page.devtools_network_entries();
    let text = entries.iter().find(|e| e.url.ends_with("big.txt")).expect("the fetch's entry");
    assert_eq!((text.category, text.resource_kind.as_str(), text.decoded_bytes), (DevToolsResourceCategory::FetchXhr, "fetch", 70_000));
    assert_eq!((text.response_preview.as_ref().map(String::len), text.preview_truncated), (Some(64 * 1024), true));
    let gone = entries.iter().find(|e| e.url.ends_with("gone.txt")).expect("the failed fetch's entry");
    assert_eq!(gone.state, DevToolsNetState::Failed);
    assert!(gone.error.is_some());

    // Preserved, the entries of the page before stay; otherwise a navigation starts over.
    tab.page.devtools_set_preserve_network_log(true);
    tab.navigate("second.html");
    let entries = tab.page.devtools_network_entries();
    assert!(entries.iter().any(|e| e.nav_id == first_nav && e.url.ends_with("site.css")), "the old page's entries stay");
    let doc = entries.iter().find(|e| e.url.ends_with("second.html")).expect("the document's entry");
    assert_eq!((doc.category, doc.start_offset_ms, doc.status), (DevToolsResourceCategory::Doc, 0.0, Some(200)));
    assert!(doc.nav_id != first_nav && entries.iter().any(|e| e.nav_id == doc.nav_id && e.url.ends_with("app.js")));
    tab.page.devtools_set_preserve_network_log(false);
    tab.navigate("third.html");
    let entries = tab.page.devtools_network_entries();
    assert_eq!(entries.iter().map(|e| e.url.as_str()).collect::<Vec<_>>(), [format!("{BASE}third.html")]);

    let revision = tab.page.devtools_network_revision();
    tab.page.devtools_clear_network_log();
    assert!(tab.page.devtools_network_entries().is_empty() && tab.page.devtools_network_revision() > revision);

    // Markup from the host is a navigation too, though nothing is fetched for it.
    tab.navigate("second.html");
    assert_eq!(tab.page.devtools_network_entries().len(), 2);
    tab.command(PageCommand::LoadHtml { base_url: BASE.into(), html: "<!doctype html>host".into() });
    assert!(tab.page.devtools_network_entries().is_empty(), "{:#?}", tab.page.devtools_network_entries());
}

#[test]
fn devtools_sources_and_storage_crud() {
    let html = "<!doctype html><style>p{color:red}</style><link rel=stylesheet href=site.css>\n<script>window.inline = 1;</script><script src=app.js></script><p>x";
    let mut tab = tab(&[("site.css", "text/css", "a{}\nb{}"), ("app.js", "text/javascript", "window.app = 1;\n")], html);
    let sources = tab.page.devtools_sources();
    let text = |kind: DevToolsSourceKind| {
        let entry = sources.iter().find(|s| s.kind == kind).unwrap_or_else(|| panic!("no {kind:?} in {sources:#?}"));
        let content = tab.page.devtools_source_content(entry.id).expect("a listed source has content");
        assert_eq!(entry.byte_len, content.len(), "{kind:?}");
        (entry.name.clone(), entry.url.clone(), entry.line_count, content)
    };
    assert_eq!(text(DevToolsSourceKind::Document), ("page.test".into(), BASE.into(), 2, html.into()));
    assert_eq!(text(DevToolsSourceKind::InlineStyle), ("<inline #1>".into(), BASE.into(), 1, "p{color:red}".into()));
    assert_eq!(text(DevToolsSourceKind::Stylesheet), ("site.css".into(), format!("{BASE}site.css"), 2, "a{}\nb{}".into()));
    assert_eq!(text(DevToolsSourceKind::InlineScript), ("<inline #1>".into(), BASE.into(), 1, "window.inline = 1;".into()));
    assert_eq!(text(DevToolsSourceKind::Script), ("app.js".into(), format!("{BASE}app.js"), 2, "window.app = 1;\n".into()));
    assert_eq!(sources.len(), 5);
    assert_eq!(tab.page.devtools_source_content(u64::MAX), None);

    use DevToolsStorageKind::{Local, Session};
    let pairs = |list: &[(&str, &str)]| list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
    tab.eval("localStorage.setItem('a', '1'); sessionStorage.setItem('s', 'x'); 0");
    assert_eq!(tab.page.devtools_storage_entries(Local), pairs(&[("a", "1")]));
    assert_eq!(tab.page.devtools_storage_entries(Session), pairs(&[("s", "x")]));
    assert_eq!(tab.page.devtools_set_storage_entry(Local, "b".into(), "2".into()), Ok(()));
    assert_eq!(tab.eval("localStorage.getItem('b') + localStorage.length"), "22", "script sees the panel's write");
    assert!(tab.page.devtools_remove_storage_entry(Local, "a") && !tab.page.devtools_remove_storage_entry(Local, "a"));
    assert_eq!(tab.eval("localStorage.getItem('a')"), "null");
    assert_eq!(tab.page.devtools_storage_entries(Local), pairs(&[("b", "2")]));
    tab.page.devtools_clear_storage(Session);
    assert_eq!(tab.eval("sessionStorage.length + ':' + localStorage.length"), "0:1", "clearing one area leaves the other");
    let too_big = "x".repeat(RuntimeConfig::default().storage_quota_bytes + 1);
    assert!(tab.page.devtools_set_storage_entry(Session, "big".into(), too_big).is_err(), "the page's quota holds for the panel");
}

const BOX_PAGE: &str = "<!doctype html><div id=box style='width:10px;height:10px;background:red'></div>";

#[test]
fn devtools_perf_idle_zero_overhead_and_rolling_window() {
    let mut tab = tab(&[], BOX_PAGE);
    // Closed: frames go out and nothing is sampled, counted or revised.
    let revision = tab.page.devtools_perf_revision();
    tab.eval("box.style.width = '20px'; 0");
    tab.page.devtools_record_render_profile(1, 2, 3, 50., 50., 50., 1, 1);
    assert!(tab.frames_sent() >= 2 && tab.page.devtools_perf_rolling().0.is_empty());
    assert_eq!(tab.page.devtools_perf_rolling().1, Default::default());
    assert_eq!((tab.page.devtools_perf_revision(), tab.page.devtools_is_perf_recording()), (revision, false));
    assert!(tab.page.devtools_perf_last_trace().is_none());

    tab.page.devtools_set_perf_monitoring(true);
    for i in 0..130 {
        tab.eval(&format!("box.style.width = '{}px'; 0", 30 + i));
    }
    let (frames, stats) = tab.page.devtools_perf_rolling();
    assert_eq!(frames.len(), 120, "the window keeps the newest 120 frames");
    assert_eq!((frames[0].frame_seq, frames[119].frame_seq), (11, 130));
    assert!(frames.windows(2).all(|w| w[0].timestamp_ms <= w[1].timestamp_ms));
    let newest = &frames[119];
    assert!(newest.dom_nodes > 0 && newest.layout_boxes > 0 && newest.display_items > 0 && newest.layout_passes >= 1);
    assert!(newest.style_dirty_count > 0 && newest.forced_sync_layouts == 0);
    assert_eq!(newest.frame_total_us, newest.phases.total_engine_us(), "without forced layouts a frame is its phases");
    let mut sorted: Vec<u32> = frames.iter().map(|f| f.frame_total_us).collect();
    sorted.sort_unstable();
    let ms = |us: u32| us as f32 / 1000.0;
    assert_eq!((stats.p50_ms, stats.p95_ms, stats.max_ms), (ms(sorted[60]), ms(sorted[114]), ms(sorted[119])));
    assert!(stats.fps >= 1.0 && stats.dom_nodes == newest.dom_nodes as usize && stats.total_thrash_events == 0);

    // The renderer's numbers join the newest frame; the same frame drawn again replaces them.
    let (before, revision) = (newest.frame_total_us, tab.page.devtools_perf_revision());
    tab.page.devtools_record_render_profile(100, 200, 50, 90., 80., 70., 3, 2);
    tab.page.devtools_record_render_profile(10, 20, 5, 90., 80., 70., 3, 2);
    let (frames, stats) = tab.page.devtools_perf_rolling();
    assert_eq!((frames[119].phases.raster_plan_us, frames[119].phases.raster_draw_us, frames[119].phases.gpu_upload_us), (10, 20, 5));
    assert_eq!(frames[119].frame_total_us, before + 35);
    assert_eq!((stats.glyph_cache_hit_pct, stats.image_cache_hit_pct, stats.svg_cache_hit_pct, stats.culled_items, stats.layers), (90., 80., 70., 3, 2));
    assert!(tab.page.devtools_perf_revision() > revision);

    tab.page.devtools_set_perf_monitoring(false);
    tab.eval("box.style.width = '5px'; 0");
    assert_eq!(tab.page.devtools_perf_rolling().0.last().map(|f| f.frame_seq), Some(130), "off again, no frame is sampled");
    tab.page.devtools_perf_clear();
    assert!(tab.page.devtools_perf_rolling().0.is_empty());
}

#[test]
fn devtools_perf_recording_captures_phases_slowest_hot_selectors_and_thrash() {
    // The script writes a style and reads geometry four times in one turn.
    let mut tab = tab_with(&[], r#"<!doctype html><style>
        .grid { display: grid; grid-template-columns: 1fr 1fr } .row { display: flex } #feed div { padding: 1px } table { width: 100% }
        </style><div id=feed class=grid><div class=row><span>a</span><span>b</span></div><div>text</div></div>
        <table><tr><td>cell</td></tr></table>
        <script>const el = document.getElementById('feed');
        for (let i = 0; i < 4; i++) { el.style.width = (100 + i * 10) + 'px'; el.offsetWidth; }</script>"#,
        |page| page.devtools_start_perf_recording());
    assert!(tab.page.devtools_is_perf_recording());
    let trace = tab.page.devtools_stop_perf_recording();
    assert!(!tab.page.devtools_is_perf_recording());
    assert_eq!(tab.page.devtools_perf_last_trace(), Some(&trace));
    assert!(tab.page.devtools_perf_rolling().0.is_empty(), "a recording does not fill the monitor's window");

    assert_eq!(trace.url, BASE);
    assert!(!trace.frames.is_empty() && trace.duration_ms > 0.0);
    let sum = |phase: fn(&makepad_web_runtime::FramePhaseTimings) -> u32| trace.frames.iter().map(|f| phase(&f.phases)).sum::<u32>();
    assert!(sum(|p| p.style_recalc_us) > 0 && sum(|p| p.layout_total_us) > 0 && sum(|p| p.js_exec_us) > 0, "{:#?}", trace.frames);
    assert!(sum(|p| p.layout_bfc_us + p.layout_flex_us + p.layout_grid_us + p.layout_ifc_us + p.layout_table_us) > 0, "layout is split by formatting context");
    assert!(trace.frames.iter().map(|f| u32::from(f.forced_sync_layouts)).sum::<u32>() >= 3);

    let thrash = trace.layout_thrash.first().expect("the script's loop is layout thrash");
    assert!(thrash.forced_layouts >= 3 && trace.stats.total_thrash_events == 1, "{:?}", trace.layout_thrash);
    let ids: Vec<u32> = tab.page.devtools_dom_snapshot(500).nodes.iter().map(|n| n.node_id).collect();
    assert!(!trace.slowest_elements.is_empty() && trace.slowest_elements.len() <= 16);
    assert!(trace.slowest_elements.iter().all(|e| ids.contains(&e.node_id) && !e.label.is_empty() && e.self_us <= e.total_us), "{:#?}", trace.slowest_elements);
    assert!(trace.slowest_elements.iter().any(|e| e.label == "div#feed.grid" && e.kind == "grid"), "{:#?}", trace.slowest_elements);
    let hot = trace.hot_selectors.iter().find(|h| h.selector == "#feed div").unwrap_or_else(|| panic!("{:#?}", trace.hot_selectors));
    assert!(hot.candidates >= hot.full_checks && hot.full_checks >= hot.matches && hot.matches >= 2 && hot.source == "<style> #1", "{hot:?}");

    // The trace is JSON the page's own parser reads, in Chrome's trace event shape.
    tab.page.devtools_set_storage_entry(DevToolsStorageKind::Session, "trace".into(), trace.to_chrome_trace_json()).unwrap();
    assert_eq!(tab.eval(r#"const t = JSON.parse(sessionStorage.getItem('trace')), s = t.makepadSummary;
        [t.traceEvents.length > 0, t.traceEvents.every(e => e.ph === 'X' && e.dur > 0 && e.ts >= 0),
         t.traceEvents.some(e => e.name === 'frame' && e.args.frame_seq === 1), t.traceEvents.some(e => e.name === 'js_exec'),
         s.url, s.frames, s.slowest_elements.length > 0, s.hot_selectors.some(h => h.selector === '#feed div'),
         s.layout_thrash[0].forced_layouts >= 3].join()"#),
        format!("true,true,true,true,{BASE},{},true,true,true", trace.frames.len()));
}

#[test]
fn elements_reads_one_level_and_reveals_only_ancestors() {
    use makepad_web_runtime::DevToolsDomSnapshot as Snapshot;
    let html = format!("<main><article><em id=found>ok</em></article>{}</main>", "<section><i>other</i></section>".repeat(128));
    let tab = tab(&[], &html);
    let doc = tab.page.devtools_dom_snapshot(Snapshot::children_of(0));
    assert_eq!(doc.nodes.iter().map(|n| n.tag.as_str()).collect::<Vec<_>>(), ["html", "head", "body"]);
    let body = tab.page.devtools_dom_snapshot(Snapshot::children_of(doc.nodes[2].node_id));
    assert_eq!(body.nodes.len(), 1);
    assert_eq!(body.nodes[0].child_count, 129);
    let main = tab.page.devtools_dom_snapshot(Snapshot::children_of(body.nodes[0].node_id));
    assert_eq!(main.nodes.len(), 129);
    assert!(main.nodes.iter().all(|n| n.depth == 3 && n.child_count == 1));
    let path = tab.page.devtools_dom_snapshot(Snapshot::path_to(tab.node("found").unwrap()));
    assert_eq!(path.nodes.iter().map(|n| n.tag.as_str()).collect::<Vec<_>>(), ["html", "body", "main", "article", "em"]);
    assert_eq!(path.nodes.iter().filter(|n| n.tag == "section").count(), 0);
    let first = tab.page.devtools_dom_snapshot(Snapshot::page_after(0));
    let second = tab.page.devtools_dom_snapshot(Snapshot::page_after(first.nodes.last().unwrap().node_id));
    assert!(!first.nodes.is_empty() && !second.nodes.is_empty());
    let last = second.nodes.last().unwrap().node_id;
    assert!(tab.page.devtools_dom_snapshot(Snapshot::page_after(last)).nodes.is_empty());
    let whole = tab.page.devtools_dom_snapshot(usize::MAX);
    assert_eq!(first.nodes.into_iter().chain(second.nodes).collect::<Vec<_>>(), whole.nodes);
}
