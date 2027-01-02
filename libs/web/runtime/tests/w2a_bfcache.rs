#![forbid(unsafe_code)]
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_runtime::{MemoryPressureLevel, PageSession, ResourceOp, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn eval(tab: &mut PageSession, src: &str) -> String {
    tab.handle_command(PageCommand::EvalJs { id: 1, source: src.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|e| match e {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "{src}: {value}");
                Some(value)
            }
            _ => None,
        }).unwrap()
}

#[test]
fn w2a_bfcache_budget_and_eviction() {
    let mut http = MockTransport::default();
    let url = |i| format!("https://a.test/p{i}");
    for i in 0..10 {
        let mut res = RawHttpResponse::new(200, format!(r#"<title>{i}</title><div style="height:1500px">hello</div>
            <script>window.next = (() => {{let x=0; return () => ++x}})();
            window.events = []; onpagehide = e => events.push('hide:' + e.persisted);
            onpageshow = e => events.push('show:' + e.persisted);</script>"#).as_bytes());
        res.headers.push(("content-type".into(), "text/html".into()));
        if i == 7 { res.headers.push(("Cache-Control".into(), "private, No-Store".into())); }
        http.insert("GET", &Url::parse(&url(i)).unwrap(), res);
    }
    let mut tab = PageSession::with_transport(Size::new(320., 180.), RuntimeConfig::default(), http);
    for i in 0..10 {
        tab.handle_command(PageCommand::Navigate { url: url(i) }, &mut FixedTextMeasurer);
        tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
        assert_eq!(tab.title(), i.to_string());
        assert_eq!(eval(&mut tab, "scrollTo(0,120); next()"), "1");
        assert!(tab.bfcache_entries() <= 6 && tab.bfcache_bytes() <= 64 << 20);
    }
    assert!(tab.bfcache_bytes() > 0);
    tab.handle_command(PageCommand::Back, &mut FixedTextMeasurer);
    assert_eq!(tab.title(), "8");
    assert_eq!(eval(&mut tab, "var prior = performance.mark('prior'); prior.navigationId > 0"), "true");
    assert_eq!(eval(&mut tab, "[next(),scrollY,events.join('|')].join()"), "2,120,show:false|hide:true|show:true");
    tab.handle_command(PageCommand::Back, &mut FixedTextMeasurer);
    tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert_eq!(tab.title(), "7");
    assert_eq!(eval(&mut tab, "next()"), "1");
    tab.handle_command(PageCommand::Forward, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut tab, "next()"), "3");
    assert_eq!(eval(&mut tab, "performance.mark('restored').navigationId > prior.navigationId"), "true");
    // Restoring a live realm preserves its original performance timeline.
    // The legacy and current APIs must describe the same navigation.
    assert_eq!(eval(&mut tab, "[performance.getEntriesByType('navigation')[0].type,performance.navigation.type].join()"), "navigate,0");
    let bytes = tab.bfcache_bytes();
    assert!(bytes > 0);
    tab.set_bfcache_budget(bytes - 1);
    assert!(tab.bfcache_bytes() < bytes);
    tab.memory_pressure(MemoryPressureLevel::Critical);
    assert_eq!((tab.bfcache_entries(), tab.bfcache_bytes()), (0, 0));
}

fn serve(http: &mut MockTransport, url: &str, mime: &str, body: &[u8]) {
    let mut res = RawHttpResponse::new(200, body);
    res.headers.push(("content-type".into(), mime.into()));
    http.insert("GET", &Url::parse(url).unwrap(), res);
}

/// A page with a raster picture, an SVG picture, an inline `<svg>` and a webfont is kept within
/// its site; going back uploads them all again, after the renderer's `Clear`, before its frame.
/// A page guarding unsaved work with `beforeunload` is never kept.
#[test]
fn w2a_bfcache_restores_pictures_and_fonts_and_skips_beforeunload() {
    let png: &[u8] = &[
        137,80,78,71,13,10,26,10,0,0,0,13,73,72,68,82,0,0,0,4,0,0,0,4,8,6,0,0,0,169,241,158,126,
        0,0,0,18,73,68,65,84,120,218,99,248,207,192,240,31,25,51,144,46,0,0,60,64,31,225,26,
        243,165,72,0,0,0,0,73,69,78,68,174,66,96,130,
    ];
    let script = "<script>window.n = (window.n || 0) + 1; window.events = []; onpageshow = e => events.push('show:' + e.persisted);</script>";
    let mut http = MockTransport::default();
    serve(&mut http, "https://a.test/dot.png", "image/png", png);
    serve(&mut http, "https://a.test/icon.svg", "image/svg+xml", br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="3"/>"#);
    serve(&mut http, "https://a.test/brand.ttf", "font/ttf", include_bytes!("../../../../widgets/resources/IBMPlexSans-Text.ttf"));
    serve(&mut http, "https://a.test/kept", "text/html", format!("<title>kept</title>\
        <style>@font-face{{font-family:Brand;src:url(/brand.ttf)}} p{{font-family:Brand}}</style><p>text</p>\
        <img src=/dot.png><img src=/icon.svg><svg width=8 height=8><rect width=8 height=8 fill=red /></svg>{script}").as_bytes());
    serve(&mut http, "https://a.test/guarded", "text/html", format!("<title>guarded</title>{script}\
        <script>onbeforeunload = () => {{}}</script>").as_bytes());
    serve(&mut http, "https://a.test/next", "text/html", b"<title>next</title>");
    let mut tab = PageSession::with_transport(Size::new(320., 180.), RuntimeConfig::default(), http);
    let go = |tab: &mut PageSession, url: &str| {
        tab.handle_command(PageCommand::Navigate { url: url.into() }, &mut FixedTextMeasurer);
        tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    };
    go(&mut tab, "https://a.test/kept");
    assert_eq!(tab.stats().fonts_loaded, 1);
    go(&mut tab, "https://a.test/next");
    assert_eq!(tab.bfcache_entries(), 1);
    let events = tab.handle_command(PageCommand::Back, &mut FixedTextMeasurer);
    assert_eq!(tab.title(), "kept");
    assert_eq!(eval(&mut tab, "events.join()"), "show:false,show:true");
    let ops: Vec<&ResourceOp> = events.iter().filter_map(|e| match e { RuntimeEvent::Resource(op) => Some(op), _ => None }).collect();
    let clear = ops.iter().position(|op| matches!(op, ResourceOp::Clear)).expect("the renderer starts over");
    let after = &ops[clear + 1..];
    assert!(after.iter().any(|op| matches!(op, ResourceOp::PutFont { family, .. } if family == "Brand")), "the webfont");
    assert!(after.iter().any(|op| matches!(op, ResourceOp::PutImageEncoded { width: 4, height: 4, .. }
        | ResourceOp::PutImageRgba { width: 4, height: 4, .. })), "the raster picture");
    assert_eq!(after.iter().filter(|op| matches!(op, ResourceOp::PutSvg { .. })).count(), 2, "the SVG picture and the inline SVG");

    go(&mut tab, "https://a.test/guarded");
    go(&mut tab, "https://a.test/next");
    tab.handle_command(PageCommand::Back, &mut FixedTextMeasurer);
    tab.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert_eq!(tab.title(), "guarded");
    assert_eq!(eval(&mut tab, "[n, events.join()].join()"), "1,show:false", "loaded again, never kept");
}
