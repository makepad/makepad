//! `<iframe>` documents as the user sees and uses them: styled, laid out and painted
//! inside the frame's box (clipped, scrolled, two levels deep), clicked, focused and typed
//! into, with their scripts in their own realm; a search page's textarea form; links that
//! open tabs or run script; responses that download; and the DevTools DOM view.
#![forbid(unsafe_code)]

use makepad_web_net::{MockTransport, NetError, NetLimits, NetTransport, RawHttpRequest, RawHttpResponse, Url};
use makepad_web_paint::{rasterize_display_list, RgbaFramebuffer};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, FixedTextMeasurer, PageCommand, PageEvent, Size, WebInputEvent};
use std::sync::Arc;
use std::time::Duration;

const BASE: &str = "https://page.test/";
const WAIT: Duration = Duration::from_secs(4);
const RED: Color = Color::rgb(255, 0, 0);
const GREEN: Color = Color::rgb(0, 255, 0);
const BLUE: Color = Color::rgb(0, 0, 255);
const WHITE: Color = Color::rgb(255, 255, 255);

/// The site, shared so a test can read the requests the page made.
struct Site(Arc<MockTransport>);

impl NetTransport for Site {
    fn round_trip(&self, request: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.0.round_trip(request, limits)
    }
}

struct Tab {
    mock: Arc<MockTransport>,
    page: PageSession,
    /// Every event the page sent that was not an eval result.
    events: Vec<RuntimeEvent>,
}

/// A tab on `BASE` whose site answers `routes` as `(path, status, headers, body)`.
fn tab(routes: &[(&str, u16, &[(&str, &str)], &str)], html: &str) -> Tab {
    let mut mock = MockTransport::default();
    for &(path, status, headers, body) in routes {
        let url = Url::parse_with_base(path, &Url::parse(BASE).unwrap()).unwrap();
        let mut response = RawHttpResponse::new(status, body.as_bytes());
        response.headers = headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        mock.insert("GET", &url, response);
    }
    let mock = Arc::new(mock);
    let page = PageSession::with_transport(Size::new(800., 400.), RuntimeConfig::default(), Site(mock.clone()));
    let mut tab = Tab { mock, page, events: Vec::new() };
    tab.command(PageCommand::LoadHtml { base_url: BASE.into(), html: html.into() });
    tab.idle();
    tab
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
    /// Polls until `expression` is true in the top-level realm.
    fn until(&mut self, expression: &str) {
        let deadline = std::time::Instant::now() + WAIT;
        while self.eval(expression) != "true" {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {expression}");
            self.idle();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn input(&mut self, input: WebInputEvent) {
        self.command(PageCommand::Input(input));
    }
    fn click(&mut self, x: f32, y: f32) {
        self.input(WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 });
        self.input(WebInputEvent::MouseUp { x, y, button: 0 });
    }
    fn key(&mut self, key: &str) {
        let (key, code) = (key.to_string(), String::new());
        self.input(WebInputEvent::KeyDown { key: key.clone(), code: code.clone(), shift: false, ctrl: false, alt: false, meta: false });
        if key.chars().count() == 1 {
            self.input(WebInputEvent::TextInput { text: key.clone() });
        }
        self.input(WebInputEvent::KeyUp { key, code, shift: false, ctrl: false, alt: false, meta: false });
    }
    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(&c.to_string());
        }
    }
    /// The last frame the page built, rasterized.
    fn raster(&mut self) -> RgbaFramebuffer {
        self.idle();
        rasterize_display_list(self.page.display_list().expect("a built frame"), &Default::default())
    }
}

fn assert_pixel(fb: &RgbaFramebuffer, x: u32, y: u32, expected: Color, what: &str) {
    assert_eq!(fb.pixel(x, y), expected, "{what} at ({x}, {y})");
}

#[test]
fn iframe_srcdoc_styles_layouts_and_paints_into_display_list() {
    let mut tab = tab(&[], "<style>body{margin:0;background:#fff}\
        iframe{position:absolute;left:20px;top:30px;width:200px;height:100px;border:0}</style>\
        <iframe srcdoc=\"<style>html,body{margin:0;background:#0f0}#box{width:30px;height:20px;margin-left:50px;background:#f00}</style><div id=box></div>\"></iframe>");
    let snapshot = tab.page.devtools_dom_snapshot(100);
    let child_box = snapshot.nodes.iter().find(|n| n.id_attr == "box").expect("the child's element").node_id;
    let laid_out = tab.page.devtools_node_styles(child_box).1.expect("the child's box").border_box;
    assert_eq!((laid_out.x, laid_out.y, laid_out.width, laid_out.height), (50., 0., 30., 20.), "child layout in the frame's viewport");
    let fb = tab.raster();
    assert_pixel(&fb, 20 + 55, 30 + 5, RED, "the child's styled box, offset by the frame's content box");
    assert_pixel(&fb, 20 + 5, 30 + 50, GREEN, "the child's canvas background fills the frame");
    assert_pixel(&fb, 10, 10, WHITE, "the parent page outside the frame");
    assert_pixel(&fb, 20 + 210, 30 + 50, WHITE, "right of the frame");
}

#[test]
fn iframe_nested_two_levels_clips_and_scrolls() {
    let inner = "<style>html,body{margin:0}#a{height:60px;background:#f00}#b{height:400px;background:#0f0}</style><div id=a></div><div id=b></div>";
    let mut tab = tab(&[], &format!("<style>body{{margin:0;background:#fff}}iframe{{display:block;width:300px;height:200px;border:0}}</style>\
        <iframe srcdoc=\"<style>html,body{{margin:0;background:#00f}}iframe{{display:block;margin:20px;width:100px;height:60px;border:0}}</style><iframe srcdoc='{inner}'></iframe>\"></iframe>"));
    tab.until("frames[0].frames.length === 1 && frames[0].frames[0].document.readyState === 'complete'");
    let fb = tab.raster();
    assert_pixel(&fb, 70, 50, RED, "the inner document's top block, two frames deep");
    assert_pixel(&fb, 70, 90, BLUE, "the inner document's overflow is clipped to its frame");
    assert_pixel(&fb, 10, 10, BLUE, "the outer document around the inner frame");
    assert_pixel(&fb, 350, 50, WHITE, "the top page beside the outer frame");
    tab.input(WebInputEvent::Wheel { x: 70., y: 50., dx: 0., dy: 100. });
    let fb = tab.raster();
    assert_pixel(&fb, 70, 50, GREEN, "the wheel scrolled the inner document under the pointer");
    assert_pixel(&fb, 70, 90, BLUE, "still clipped after scrolling");
    assert_eq!(tab.eval("scrollY"), "0", "the top page did not scroll");
}

#[test]
fn iframe_click_focus_typing_and_form_submit_route_to_child_realm() {
    let child = "<style>body{margin:0}input{display:block;width:200px;height:30px;margin:0;border:0;padding:0}</style>\
        <form action=/child-result><input name=q id=q></form><script>var log=[];\
        q.addEventListener('focus',()=>log.push('focus'));q.addEventListener('keypress',e=>log.push('press:'+e.key+e.keyCode));\
        q.addEventListener('input',()=>log.push('input:'+q.value));\
        document.addEventListener('click',e=>log.push('click:'+e.clientX+','+e.clientY+':'+(window.frameElement?'child':'top')))</script>";
    let mut tab = tab(&[("child-result?q=hi", 200, &[("content-type", "text/html")], "<title>Child result</title>")],
        &format!("<style>body{{margin:0}}iframe{{position:absolute;left:20px;top:30px;width:300px;height:100px;border:0}}</style>\
        <script>var log=['top'];</script><iframe srcdoc=\"{child}\"></iframe>"));
    tab.click(30., 45.);
    tab.type_text("hi");
    assert_eq!(tab.eval("frames[0].log.join('|')"), "focus|click:10,15:child|press:h104|input:h|press:i105|input:hi",
        "frame-local coordinates, focus and keys reach the child document's listeners");
    assert_eq!(tab.eval("frames[0].document.activeElement.id + ',' + frames[0].q.value"), "q,hi");
    tab.key("Enter");
    tab.until("frames[0].document.title === 'Child result'");
    assert_eq!(tab.eval("frames[0].location.href"), format!("{BASE}child-result?q=hi"), "the form submitted into its own frame");
    assert_eq!(tab.eval("location.href + '|' + log.join()"), format!("{BASE}|top"), "the top page stayed and heard nothing");
}

#[test]
fn iframe_post_message_runs_listener_in_child_realm() {
    let child = "<script>var marker='child',got=[];window.addEventListener('message',e=>{got.push(e.data+':'+marker);\
        e.source.postMessage('pong:'+marker,'*')})</script>";
    let mut tab = tab(&[], &format!("<script>var marker='top',pong;window.addEventListener('message',e=>{{\
        pong=e.data+':'+marker+':'+(e.source===frames[0])}})</script><iframe srcdoc=\"{child}\"></iframe>"));
    tab.until("frames.length === 1 && frames[0].document.readyState === 'complete'");
    tab.eval("frames[0].postMessage('ping','*')");
    tab.until("pong !== undefined");
    assert_eq!(tab.eval("frames[0].got.join()"), "ping:child", "the child's listener ran with the child's globals");
    assert_eq!(tab.eval("pong"), "pong:child:top:true", "the reply ran in the top realm with the frame as its source");
}

#[test]
fn iframe_external_stylesheet_and_403_html_render() {
    let html = [("content-type", "text/html")];
    let mut tab = tab(&[
        ("styled.html", 200, &html, "<link rel=stylesheet href=frame.css><div id=x></div>"),
        ("frame.css", 200, &[("content-type", "text/css")], "html,body{margin:0;background:#f00}#x{height:10px}"),
        ("denied.html", 403, &html, "<style>html,body{margin:0;background:#00f}</style><p>Forbidden"),
    ], "<style>body{margin:0;background:#fff}iframe{display:block;width:100px;height:50px;border:0}</style>\
        <iframe src=styled.html></iframe><iframe src=denied.html></iframe>");
    tab.until("frames.length === 2 && frames[1].document.readyState === 'complete' && frames[0].document.readyState === 'complete'");
    assert!(tab.mock.requests().iter().any(|r| r.url.path() == "/frame.css"), "the frame's own style sheet was fetched");
    let fb = tab.raster();
    assert_pixel(&fb, 50, 25, RED, "the frame styled by its linked sheet");
    assert_pixel(&fb, 50, 75, BLUE, "the 403 response's HTML is shown, not an error");
    assert_pixel(&fb, 150, 25, WHITE, "the page beside the frames");
}

#[test]
fn google_homepage_textarea_search_form_submission() {
    let mut tab = tab(&[("search?q=rust&sca_esv=abc", 200, &[("content-type", "text/html")], "<title>rust - Search</title>")],
        "<style>body{margin:0}textarea{display:block;width:300px;height:40px;margin:0}</style>\
        <form action=/search id=f><textarea name=q id=q></textarea><input type=hidden name=sca_esv value=abc></form>\
        <script>var seen=[];q.addEventListener('beforeinput',e=>seen.push('before:'+e.inputType+':'+e.data));\
        q.addEventListener('keypress',e=>{seen.push('press:'+e.key+':'+e.keyCode);\
        if(e.key==='Enter'){e.preventDefault();f.requestSubmit()}})</script>");
    assert_eq!(tab.eval("[navigator.plugins.length, navigator.plugins[4].name, navigator.plugins.namedItem('PDF Viewer').filename, \
        navigator.mimeTypes.length, navigator.mimeTypes.namedItem('text/pdf').enabledPlugin.name, navigator.mimeTypes.item(9), \
        navigator.connection === undefined, navigator.deviceMemory === undefined, window.opener].join('|')"),
        "5|WebKit built-in PDF|internal-pdf-viewer|2|PDF Viewer||false|false|", "the Chrome navigator a search page probes");
    assert_eq!(tab.eval("var t = performance.timing; [t.navigationStart > 0, t.navigationStart <= t.domLoading, \
        t.domLoading <= t.domInteractive, t.domInteractive <= t.domContentLoadedEventEnd, t.domContentLoadedEventEnd <= t.loadEventEnd, \
        t.redirectStart, JSON.parse(JSON.stringify(t)).loadEventEnd === t.loadEventEnd].join()"),
        "true,true,true,true,true,0,true", "performance.timing milestones in order after load");
    tab.click(10., 10.);
    tab.type_text("ru");
    assert_eq!(tab.eval("seen.join('|') + '|' + q.value"), "press:r:114|before:insertText:r|press:u:117|before:insertText:u|ru");
    tab.type_text("st");
    tab.key("Enter");
    tab.until("document.title === 'rust - Search'");
    assert_eq!(tab.eval("location.href"), format!("{BASE}search?q=rust&sca_esv=abc"), "a canceled keypress added no newline");
}

#[test]
fn target_blank_link_emits_open_url_new_tab() {
    let mut tab = tab(&[], "<style>body{margin:0}a{display:block;width:100px;height:20px}</style>\
        <a href=/doc target=_blank>doc</a><a href=\"javascript:window.ran=(window.ran||0)+1\">run</a>");
    tab.click(10., 10.);
    let open: Vec<(String, bool)> = tab.events.iter().filter_map(|e| match e {
        RuntimeEvent::OpenUrl { url, new_tab, .. } => Some((url.clone(), *new_tab)),
        _ => None,
    }).collect();
    assert_eq!(open, vec![(format!("{BASE}doc"), true)], "one new tab for the target=_blank link");
    tab.click(10., 30.);
    tab.idle();
    assert_eq!(tab.eval("window.ran + '|' + location.href"), format!("1|{BASE}"), "the javascript: link ran in place");
}

#[test]
fn content_disposition_attachment_emits_download_requested() {
    let mut tab = tab(&[
        ("report", 200, &[("content-type", "text/plain"), ("content-disposition", "attachment; filename=\"report.txt\"")], "hello"),
        ("page.html", 200, &[("content-type", "text/html")], "<p>shown"),
    ], "<title>Page</title><style>body{margin:0}a{display:block;width:100px;height:20px}</style>\
        <a href=page.html download=saved.html>save</a>");
    tab.eval("location.href = '/report'");
    tab.idle();
    tab.click(10., 10.);
    tab.idle();
    let downloads: Vec<(String, String, String, Vec<u8>)> = tab.events.iter().filter_map(|e| match e {
        RuntimeEvent::DownloadRequested { url, filename, mime, bytes, .. } => Some((url.clone(), filename.clone(), mime.clone(), bytes.clone())),
        _ => None,
    }).collect();
    assert_eq!(downloads, vec![
        (format!("{BASE}report"), "report.txt".into(), "text/plain".into(), b"hello".to_vec()),
        (format!("{BASE}page.html"), "saved.html".into(), "text/html".into(), b"<p>shown".to_vec()),
    ], "an attachment response and an <a download> each become a download");
    assert_eq!(tab.eval("document.title + '|' + location.href"), format!("Page|{BASE}"), "the page stays where it was");
}

#[test]
fn devtools_dom_snapshot_and_computed_styles() {
    let mut tab = tab(&[], "<style>#main{width:200px;padding:5px;margin:10px;border:2px solid #000;color:rgb(255,0,0)}</style>\
        <div id=main class=\"hero big\"><p>Hello   world</p><span>x</span></div><iframe srcdoc=\"<b id=inner>child</b>\"></iframe>");
    tab.until("frames.length === 1 && frames[0].document.readyState === 'complete'");
    let snapshot = tab.page.devtools_dom_snapshot(500);
    let rows: Vec<String> = snapshot.nodes.iter().map(|n| format!("{}{}#{}.{}:{}:{}", " ".repeat(n.depth as usize), n.tag, n.id_attr, n.classes, n.text_preview, n.child_count)).collect();
    assert_eq!(rows, [
        "html#.::2", " head#.::1", "  style#.:#main{width:200px;padding:5px;margin:10px;border:2px solid #000;color:rgb(255,0,…:0",
        " body#.::2", "  div#main.hero big::2", "   p#.:Hello world:0", "   span#.:x:0", "  iframe#.::1",
        "   html#.::2", "    head#.::0", "    body#.::1", "     b#inner.:child:0",
    ], "tree order and depth, through the iframe into its document");
    assert!(snapshot.nodes.iter().filter(|n| n.is_iframe).count() == 1, "the iframe is marked");
    assert_eq!(tab.page.devtools_dom_snapshot(3).nodes.len(), 3, "max_nodes bounds the walk");

    let main = snapshot.nodes.iter().find(|n| n.id_attr == "main").unwrap().node_id;
    let (styles, boxes) = tab.page.devtools_node_styles(main);
    let style = |name: &str| styles.iter().find(|s| s.name == name).map(|s| s.value.clone()).unwrap_or_default();
    assert_eq!([style("display"), style("width"), style("color"), style("padding-left")], ["block", "200px", "rgb(255, 0, 0)", "5px"]);
    let boxes = boxes.expect("a laid-out box");
    assert_eq!((boxes.margin.left, boxes.border.top, boxes.padding.right, boxes.content_box.width), (10., 2., 5., 200.), "box model edges");
    assert_eq!(boxes.border_box.width, 214., "content + padding + border");
    let inner = snapshot.nodes.iter().find(|n| n.id_attr == "inner").unwrap().node_id;
    let (styles, boxes) = tab.page.devtools_node_styles(inner);
    assert_eq!(styles.iter().find(|s| s.name == "font-weight").map(|s| s.value.as_str()), Some("700"), "the frame's own styles");
    assert!(boxes.is_some(), "the frame's element has a box");
    assert_eq!(tab.page.devtools_node_styles(0), (Vec::new(), None), "no node 0");

    tab.eval("document.body.appendChild(document.createElement('hr'))");
    assert!(tab.page.devtools_dom_snapshot(500).dom_generation > snapshot.dom_generation, "mutations move the generation");
}
