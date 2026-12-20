//! The page runtime end to end, against a server on the loopback interface.

use makepad_web_dom::NodeId;
use makepad_web_layout::LayoutNodeId;
use makepad_web_runtime::{PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    Color, CursorKind, DisplayItem, DisplayList, FixedTextMeasurer, FormControlKind, PageCommand,
    PageEvent, Point, Rect, Size, WebInputEvent,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A 4 x 4 red PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
    0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x08, 0x06, 0x00, 0x00, 0x00, 0xa9, 0xf1, 0x9e, 0x7e, 0x00, 0x00, 0x00,
    0x12, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x19, 0x33, 0x90, 0x2e, 0x00,
    0x00, 0x3c, 0x40, 0x1f, 0xe1, 0x1a, 0xf3, 0xa5, 0x48, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

struct Answer {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    delay: Duration,
}

fn answer(content_type: &'static str, body: impl Into<Vec<u8>>) -> Answer {
    Answer { status: 200, content_type, body: body.into(), delay: Duration::ZERO }
}

fn html(body: impl Into<Vec<u8>>) -> Answer {
    answer("text/html; charset=utf-8", body)
}

fn css(body: &str) -> Answer {
    answer("text/css", body)
}

struct Server {
    base: String,
    hits: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(route: impl Fn(&str) -> Option<Answer> + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (seen, route) = (hits.clone(), Arc::new(route));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let (seen, route) = (seen.clone(), route.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    if reader.read_line(&mut first).is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                        line.clear();
                    }
                    let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                    seen.lock().unwrap().push(path.clone());
                    let found = route(&path).unwrap_or_else(|| Answer { status: 404, ..html("") });
                    std::thread::sleep(found.delay);
                    let head = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        found.status,
                        found.content_type,
                        found.body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).and_then(|_| stream.write_all(&found.body));
                });
            }
        });
        Server { base, hits }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn hits(&self) -> Vec<String> {
        self.hits.lock().unwrap().clone()
    }
}

fn session(config: RuntimeConfig) -> PageSession {
    PageSession::new(Size::new(800.0, 600.0), config)
}

fn send(page: &mut PageSession, command: PageCommand) -> Vec<RuntimeEvent> {
    let mut events = page.handle_command(command, &mut FixedTextMeasurer);
    events.extend(page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5)));
    assert!(!page.is_loading(), "the page did not settle");
    events
}

fn go(page: &mut PageSession, url: &str) -> Vec<RuntimeEvent> {
    send(page, PageCommand::Navigate { url: url.to_string() })
}

fn input(page: &mut PageSession, event: WebInputEvent) -> Vec<RuntimeEvent> {
    send(page, PageCommand::Input(event))
}

fn node(page: &PageSession, id: &str) -> NodeId {
    // The parsed document is the first node of its arena.
    let doc = NodeId(NonZeroU32::new(1).unwrap());
    page.dom().get_element_by_id(doc, id).unwrap_or_else(|| panic!("no element #{id}"))
}

fn layout_id(page: &PageSession, id: &str) -> LayoutNodeId {
    LayoutNodeId(node(page, id).0.get())
}

fn rect(page: &PageSession, id: &str) -> Rect {
    page.paint_tree().border_box(layout_id(page, id)).unwrap_or_else(|| panic!("#{id} has no box"))
}

fn centre(page: &PageSession, id: &str) -> (f32, f32) {
    let r = rect(page, id);
    let scroll = page.paint_tree().viewport_scroll;
    (r.x + r.width / 2.0 - scroll.x, r.y + r.height / 2.0 - scroll.y)
}

fn click(page: &mut PageSession, id: &str) -> Vec<RuntimeEvent> {
    let (x, y) = centre(page, id);
    let mut events = input(page, WebInputEvent::MouseMove { x, y });
    events.extend(input(page, WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 }));
    events.extend(input(page, WebInputEvent::MouseUp { x, y, button: 0 }));
    events
}

fn key(page: &mut PageSession, key: &str) -> Vec<RuntimeEvent> {
    let (key, code) = (key.to_string(), key.to_string());
    input(page, WebInputEvent::KeyDown { key, code, shift: false, ctrl: false, alt: false, meta: false })
}

fn page_events(events: &[RuntimeEvent]) -> impl Iterator<Item = &PageEvent> {
    events.iter().filter_map(|e| match e {
        RuntimeEvent::Page(event) => Some(event),
        _ => None,
    })
}

fn titles(events: &[RuntimeEvent]) -> Vec<String> {
    page_events(events)
        .filter_map(|e| match e {
            PageEvent::TitleChanged(title) => Some(title.clone()),
            _ => None,
        })
        .collect()
}

fn loading(events: &[RuntimeEvent]) -> Vec<bool> {
    page_events(events)
        .filter_map(|e| match e {
            PageEvent::LoadingChanged(on) => Some(*on),
            _ => None,
        })
        .collect()
}

fn list(page: &PageSession) -> &DisplayList {
    page.display_list().expect("a frame")
}

/// The painted text with its spaces taken out.
fn text(page: &PageSession) -> String {
    list(page)
        .text_runs()
        .flat_map(|run| run.text.chars())
        .filter(|c| !c.is_whitespace())
        .collect()
}

#[test]
fn http_html_css_image_svg_and_pseudos_pipeline() {
    let server = Server::start(|path| match path {
        "/" => Some(html(
            "<!doctype html><title>M1 Page</title><link rel=\"STYLESHEET\" href=\"/s.css\"><header></header>\
             <p class=star>Hi</p><img id=pic src=/i.png alt=dot><img src=/i.png>\
             <svg width=32 height=16 viewBox=\"0 0 32 16\"><rect width=\"32\" height=\"16\" fill=\"#ff0000\"/></svg>",
        )),
        "/s.css" => Some(css(
            "body{margin:0}header{height:40px;background:linear-gradient(90deg,#ff0000,#0000ff)}\
             .star::before{content:\"★ \"}img{border-radius:8px}",
        )),
        "/i.png" => Some(answer("image/png", PNG)),
        _ => None,
    });
    let mut page = session(RuntimeConfig::default());
    let events = go(&mut page, &server.url("/"));

    assert!(titles(&events).contains(&"M1 Page".to_string()), "title");
    assert_eq!(loading(&events), [true, false], "loading starts and ends once");
    assert!(
        events.iter().any(|e| matches!(
            e,
            RuntimeEvent::Resource(ResourceOp::PutImageRgba { width: 4, height: 4, rgba, .. }) if rgba.len() == 64
        ) || matches!(
            e,
            RuntimeEvent::Resource(ResourceOp::PutImageEncoded { width: 4, height: 4, rgba: Some(rgba), .. }) if rgba.len() == 64
        )),
        "the picture is decoded off the page's thread"
    );
    assert!(
        events.iter().any(|e| matches!(e, RuntimeEvent::Resource(ResourceOp::PutSvg { source, .. }) if source.contains("<rect"))),
        "the inline svg is registered"
    );
    let items = &list(&page).items;
    assert!(items.iter().any(|i| matches!(i, DisplayItem::FillGradient(_))), "gradient header");
    assert!(text(&page).contains("★Hi"), "generated content before the text: {}", text(&page));
    let image = items
        .iter()
        .position(|i| matches!(i, DisplayItem::DrawImage { rect, .. } if rect.width == 4.0 && rect.height == 4.0))
        .expect("the picture at its natural size");
    assert!(
        items[..image].iter().any(|i| matches!(i, DisplayItem::PushClip { radii, .. } if *radii != Default::default())),
        "rounded corners clip the picture"
    );
    assert!(
        items.iter().any(|i| matches!(i, DisplayItem::DrawSvg { rect, .. } if rect.width == 32.0 && rect.height == 16.0)),
        "inline svg at its size"
    );
    let stats = page.stats();
    assert_eq!((stats.images_loaded, stats.stylesheets_loaded), (1, 1), "one fetch per address");
    assert_eq!(server.hits().iter().filter(|p| *p == "/i.png").count(), 1);
}

#[test]
fn stylesheet_order_deterministic_under_out_of_order_delivery() {
    // The imported sheet arrives after both linked ones and still comes first
    // in the cascade.
    let server = Server::start(|path| match path {
        "/" => Some(html(
            "<!doctype html><link rel=stylesheet href=/a.css><link rel=stylesheet href=/b.css><p id=p>x</p>",
        )),
        "/a.css" => Some(css("@import \"imp.css\"; @import \"a.css\"; p{color:#00ff00}")),
        "/b.css" => Some(css("p{background-color:#0000ff}")),
        "/imp.css" => Some(css("p{color:#ff0000;font-size:30px;background-color:#ff0000}")),
        _ => None,
    });
    let mut page = session(RuntimeConfig::default());
    go(&mut page, &server.url("/"));

    let mut hits = server.hits();
    assert_eq!(hits.first().map(String::as_str), Some("/"));
    hits.sort();
    assert_eq!(hits, ["/", "/a.css", "/b.css", "/imp.css"], "a sheet importing itself is asked once");
    let items = &list(&page).items;
    let (color, size) = list(&page)
        .text_runs()
        .find(|run| run.text.contains('x'))
        .map(|run| (run.color, run.font.size_px))
        .expect("the paragraph's text");
    assert_eq!(color, Color { r: 0, g: 255, b: 0, a: 255 }, "the importer wins over its import");
    assert_eq!(size, 30.0, "the import applies");
    let height = rect(&page, "p").height;
    let background = items.iter().find_map(|i| match i {
        DisplayItem::FillRect { rect, color, .. } if rect.height == height => Some(*color),
        _ => None,
    });
    assert_eq!(background, Some(Color { r: 0, g: 0, b: 255, a: 255 }), "the later link wins");
}

#[test]
fn link_click_navigation_fragment_scroll_and_history_back_forward() {
    let server = Server::start(|path| match path {
        "/a" => Some(html(
            "<!doctype html><title>A</title><body style=margin:0>\
             <a id=go href=/b style=display:block;width:100px;height:40px>go</a>",
        )),
        "/b" => Some(html(
            "<!doctype html><title>B</title><body style=margin:0>\
             <a id=jump href=#sec style=display:block;height:30px>jump</a><div style=height:2000px></div>\
             <h2 id=sec>Section</h2><div style=height:2000px></div>",
        )),
        _ => None,
    });
    let mut page = session(RuntimeConfig::default());
    go(&mut page, "about:blank");
    page.replace(&server.url("/a"), &mut FixedTextMeasurer);
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(5));
    assert_eq!((page.title(), page.can_go_back()), ("A", false), "a replaced page leaves no history behind");

    let events = input(&mut page, WebInputEvent::MouseMove { x: 5.0, y: 5.0 });
    assert!(events.contains(&RuntimeEvent::HoverUrlChanged(Some(server.url("/b")))), "address under the pointer");
    assert!(page_events(&events).any(|e| *e == PageEvent::CursorChanged(CursorKind::Pointer)), "hand over a link");
    assert_eq!(page.hovered_url(), Some(server.url("/b").as_str()));

    let events = click(&mut page, "go");
    assert_eq!(page.url(), server.url("/b"));
    assert_eq!(page.title(), "B");
    assert!(events.contains(&RuntimeEvent::HoverUrlChanged(None)), "a new page forgets the hover");

    click(&mut page, "jump");
    let section = rect(&page, "sec").y;
    assert!(section > 1000.0);
    assert_eq!(page.url(), server.url("/b#sec"));
    assert_eq!(page.paint_tree().viewport_scroll.y, section, "the fragment is scrolled to");
    assert_eq!(server.hits().len(), 2, "a fragment fetches nothing");

    send(&mut page, PageCommand::Back);
    assert_eq!((page.url().to_string(), page.paint_tree().viewport_scroll.y), (server.url("/b"), 0.0));
    send(&mut page, PageCommand::Back);
    assert_eq!((page.title(), page.can_go_back(), page.can_go_forward()), ("A", false, true));
    send(&mut page, PageCommand::Forward);
    assert_eq!(page.title(), "B");
    let fetched = server.hits().len();
    send(&mut page, PageCommand::Forward);
    assert_eq!(page.url(), server.url("/b#sec"));
    assert_eq!(page.paint_tree().viewport_scroll.y, section, "the entry's scroll comes back");
    assert_eq!(server.hits().len(), fetched, "both places are in the document fetched again");
    assert!(page.can_go_back() && !page.can_go_forward());
}

#[test]
fn wheel_scroll_container_and_viewport_clamping() {
    let mut page = session(RuntimeConfig::default());
    send(
        &mut page,
        PageCommand::LoadHtml {
            base_url: "about:blank".to_string(),
            html: "<!doctype html><body style=margin:0><div id=box style=width:200px;height:100px;overflow:auto>\
                   <div style=height:400px>in</div></div><div style=height:2000px></div>"
                .to_string(),
        },
    );
    let boxes: Vec<Rect> = page.paint_tree().nodes.iter().map(|n| n.border_box).collect();
    let offset = |page: &PageSession| page.paint_tree().find(layout_id(page, "box")).unwrap().scroll_offset.y;
    let wheel = |page: &mut PageSession, x: f32, y: f32, dy: f32| input(page, WebInputEvent::Wheel { x, y, dx: 0.0, dy });

    let events = wheel(&mut page, 10.0, 10.0, 60.0);
    assert_eq!((offset(&page), page.paint_tree().viewport_scroll.y), (60.0, 0.0), "the box under the pointer");
    assert!(page_events(&events).any(|e| matches!(e, PageEvent::Frame(_))), "a scroll paints");
    assert!(!events.iter().any(|e| matches!(e, RuntimeEvent::StatsUpdated(_))), "a scroll lays nothing out");
    wheel(&mut page, 10.0, 10.0, 1000.0);
    assert_eq!(offset(&page), 300.0, "clamped to the content");
    // The box takes its remaining 240 px and chains the rest of the same wheel to the page.
    assert_eq!(page.paint_tree().viewport_scroll, Point::new(0.0, 760.0));
    wheel(&mut page, 400.0, 300.0, -760.0);
    assert_eq!(page.paint_tree().viewport_scroll, Point::ZERO);
    assert_eq!(offset(&page), 300.0, "scrolling outside the box leaves it at the end");
    wheel(&mut page, 400.0, 300.0, 120.0);
    assert_eq!(page.paint_tree().viewport_scroll, Point::new(0.0, 120.0), "outside the box the page scrolls");
    wheel(&mut page, 400.0, 300.0, -1000.0);
    assert_eq!(page.paint_tree().viewport_scroll, Point::ZERO, "clamped at the top");
    wheel(&mut page, 10.0, 10.0, 50.0);
    assert_eq!(page.paint_tree().viewport_scroll.y, 50.0, "a box at its end passes the wheel on");
    key(&mut page, "End");
    page.advance_time(Duration::from_millis(300), true, &mut FixedTextMeasurer);
    assert_eq!(page.paint_tree().viewport_scroll.y, 1500.0, "the end of the document");
    assert_eq!(boxes, page.paint_tree().nodes.iter().map(|n| n.border_box).collect::<Vec<_>>());
}

#[test]
fn form_input_typing_checkbox_radio_and_get_submission() {
    let server = Server::start(|path| match path {
        "/" => Some(html(
            "<!doctype html><style>input,label{display:block;width:120px;height:24px}</style>\
             <form action=/search?old=1><input id=q name=q maxlength=3><input id=opt type=checkbox name=opt value=1>\
             <input type=radio name=r value=x checked><input id=y type=radio name=r value=y>\
             <label id=for-opt for=opt>option</label><input name=off disabled value=no>\
             <input id=send type=submit value=Go></form>",
        )),
        p if p.starts_with("/search") => Some(html("<title>Found</title>")),
        _ => None,
    });
    let mut page = session(RuntimeConfig::default());
    go(&mut page, &server.url("/"));

    click(&mut page, "q");
    input(&mut page, WebInputEvent::TextInput { text: "abcd".to_string() });
    key(&mut page, "Backspace");
    input(&mut page, WebInputEvent::TextInput { text: "z".to_string() });
    let field = |page: &PageSession| {
        list(page).items.iter().find_map(|i| match i {
            DisplayItem::FormControl(c) => match &c.kind {
                FormControlKind::TextInput { value, focused: true, caret, .. } => Some((value.clone(), *caret)),
                _ => None,
            },
            _ => None,
        })
    };
    assert_eq!(field(&page), Some(("abz".to_string(), 3)), "typing, maxlength and backspace");
    key(&mut page, "Home");
    key(&mut page, "ArrowRight");
    assert_eq!(field(&page), Some(("abz".to_string(), 1)), "the caret moves");

    let checks = |page: &PageSession| {
        list(page)
            .items
            .iter()
            .filter_map(|i| match i {
                DisplayItem::FormControl(c) => match &c.kind {
                    FormControlKind::Checkbox { checked } | FormControlKind::Radio { checked } => Some(*checked),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    click(&mut page, "opt");
    click(&mut page, "for-opt");
    assert_eq!(checks(&page), [false, true, false], "a label clicks its control");
    click(&mut page, "opt");
    click(&mut page, "y");
    assert_eq!(checks(&page), [true, false, true], "one radio of a group");

    click(&mut page, "send");
    assert_eq!(page.title(), "Found");
    assert_eq!(page.url(), server.url("/search?q=abz&opt=1&r=y"));
    assert_eq!(server.hits().last().unwrap(), "/search?q=abz&opt=1&r=y");
}

#[test]
fn schemes_charset_and_file_sandbox_policy() {
    let dir = std::env::temp_dir().join(format!("makepad-web-runtime-m1-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("page.html"), "<title>Local</title><link rel=stylesheet href=local.css><img src=dot.png>")
        .unwrap();
    std::fs::write(dir.join("local.css"), "body{margin:0}").unwrap();
    std::fs::write(dir.join("dot.png"), PNG).unwrap();
    let mut path = dir.to_string_lossy().replace('\\', "/").replace('%', "%25").replace(' ', "%20");
    if !path.starts_with('/') {
        path.insert(0, '/');
    }
    let local = format!("file://{path}");
    let remote = local.clone();
    let server = Server::start(move |path| match path {
        "/latin" => Some(answer("text/html; charset=windows-1252", b"<title>\x80 caf\xe9</title>".to_vec())),
        "/meta" => Some(answer("text/html", "<meta charset=utf-8><title>é €</title>")),
        "/steal" => Some(html(format!(
            "<link rel=stylesheet href=\"{remote}/local.css\"><img src=\"{remote}/dot.png\">\
             <a id=f href=\"{remote}/page.html\" style=display:block>f</a>"
        ))),
        _ => None,
    });

    let allow = RuntimeConfig { allow_file_urls: true, ..RuntimeConfig::default() };
    let mut page = session(allow);
    assert_eq!(loading(&go(&mut page, "about:blank")), [true, false], "about:blank");
    go(&mut page, "data:text/html,<title>Data</title><p>hi</p>");
    assert_eq!((page.title(), text(&page).as_str()), ("Data", "hi"), "data URL");
    go(&mut page, &server.url("/latin"));
    assert_eq!(page.title(), "€ café", "windows-1252 by header");
    go(&mut page, &server.url("/meta"));
    assert_eq!(page.title(), "é €", "UTF-8 by meta");

    go(&mut page, &format!("{local}/page.html"));
    let stats = page.stats();
    assert_eq!((page.title(), stats.stylesheets_loaded, stats.images_loaded), ("Local", 1, 1), "a local page");

    let mut events = go(&mut page, &server.url("/steal"));
    let stats = page.stats();
    assert_eq!((stats.stylesheets_loaded, stats.images_loaded), (0, 0), "a web page reads no files");
    assert!(page_events(&events).any(|e| matches!(e, PageEvent::Console { .. })), "the refusal is reported");
    events = click(&mut page, "f");
    assert_eq!(page.url(), server.url("/steal"), "nor navigates to one");
    assert!(loading(&events).is_empty());

    let mut sandboxed = session(RuntimeConfig::default());
    go(&mut sandboxed, &format!("{local}/page.html"));
    assert!(text(&sandboxed).contains("Couldnotload"), "files are off unless the host allows them");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn stale_navigation_discarded_and_error_page_renders() {
    let server = Server::start(|path| match path {
        "/slow" => Some(Answer { delay: Duration::from_millis(250), ..html("<title>Slow</title>") }),
        "/fast" => Some(html("<title>Fast</title>")),
        _ => None,
    });
    let mut page = session(RuntimeConfig::default());
    let measurer = &mut FixedTextMeasurer;
    page.handle_command(PageCommand::Navigate { url: server.url("/slow") }, measurer);
    assert!(page.is_loading(), "the command does not wait for the server");
    while server.hits().is_empty() {
        std::thread::yield_now();
    }
    let events = go(&mut page, &server.url("/fast"));
    assert_eq!(page.title(), "Fast");
    assert!(!titles(&events).contains(&"Slow".to_string()), "the abandoned answer is dropped");
    assert!(!page.can_go_back(), "and never entered history");

    page.handle_command(PageCommand::Navigate { url: server.url("/slow") }, measurer);
    let events = send(&mut page, PageCommand::Stop);
    assert_eq!((page.title(), page.url()), ("Fast", server.url("/fast").as_str()), "stop keeps the page");
    assert_eq!(loading(&events), [false]);

    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dead = format!("http://127.0.0.1:{port}/");
    let events = go(&mut page, &dead);
    assert_eq!(loading(&events), [true, false]);
    assert_eq!(page.url(), dead);
    assert!(text(&page).contains("Couldnotload"), "an error page: {}", text(&page));
    go(&mut page, &server.url("/missing"));
    assert!(text(&page).contains("HTTPstatus404"), "a bare error status says so");
}
