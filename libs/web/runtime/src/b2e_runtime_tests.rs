#![forbid(unsafe_code)]

use crate::{PageSession, RuntimeEvent};
use makepad_web_net::{MockTransport, RawHttpResponse, Url};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Size};
use std::time::Duration;

fn page(mock: MockTransport, html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(700., 500.), Default::default(), mock);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, js: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: js.into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|event| match event {
            RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
                assert!(ok, "eval threw {value}: {js}"); Some(value)
            }
            _ => None,
        }).expect("eval result")
}

fn idle(page: &mut PageSession) {
    page.poll_until_idle(&mut FixedTextMeasurer, Duration::from_secs(2));
    assert!(!page.is_loading(), "document finished its load");
}

#[test]
fn poll_until_idle_pumps_raf_for_top_level_await_module() {
    let mut page = page(MockTransport::default(), "<script type=module>
        await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
        document.title = 'finished';
        </script>");
    idle(&mut page);
    assert_eq!(eval(&mut page, "document.title"), "finished");
}

#[test]
fn polling_a_continuous_raf_without_resize_observers_leaves_no_resize_pending() {
    let mut page = page(MockTransport::default(), "<div>steady</div><script>
        function animate() { requestAnimationFrame(animate); }
        requestAnimationFrame(animate);
        </script>");
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    page.poll(&mut FixedTextMeasurer);
    assert!(!page.host.raf_queue.is_empty(), "the animation queued its next frame");
    assert!(!page.host.resize_pending, "polling after layout queued a resize without observers");
    assert!(page.a11y_settle_status().is_quiet(true), "continuous animation alone should allow settling");
}

#[test]
fn contain_intrinsic_size_remembers_only_at_resize_observer_step() {
    let mut page = page(MockTransport::default(), "<style>.target{width:max-content;height:max-content;
        contain-intrinsic-size:auto 7px auto 9px}.target div{width:44px;height:30px}</style>
        <div class=target id=a><div></div></div><div class=target id=b><div></div></div><script>
        var seen=[];
        requestAnimationFrame(() => { a.style.contentVisibility='hidden'; seen.push(a.clientHeight); });
        new ResizeObserver((_,ro) => { ro.disconnect(); b.style.contentVisibility='hidden'; seen.push(b.clientHeight); }).observe(b);
        </script>");
    assert_eq!(eval(&mut page, "seen.length"), "0", "pending animation frame precedes resize observers");
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "seen.join(',')"), "9,30");
}

#[test]
fn contain_intrinsic_size_remembers_offscreen_before_content_visibility_auto() {
    let mut page = page(MockTransport::default(), "<div style='height:2000px'></div>
        <div id=t style='contain-intrinsic-size:auto 1px;contain:size'><div style='height:50px'></div></div>");
    assert_eq!(eval(&mut page, "t.offsetHeight"), "1");
    eval(&mut page, "var observed, skipped;
        t.style.contain = 'none';
        new ResizeObserver(([entry], observer) => {
            observed = entry.contentRect.height;
            observer.disconnect();
            requestAnimationFrame(() => {
                t.style.contentVisibility = 'auto';
                t.style.contain = 'size';
                skipped = t.offsetHeight;
            });
        }).observe(t)");
    assert_eq!(eval(&mut page, "[observed, typeof skipped].join()"), "50,undefined");
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "skipped"), "50", "offscreen auto uses the last rendered size");
    assert_eq!(eval(&mut page, "t.style.contentVisibility = 'visible'; t.offsetHeight"), "1");
    eval(&mut page, "t.style.containIntrinsicSize = 'none'");
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let t = page.host.page.dom.get_element_by_id(page.host.page.doc, "t").unwrap();
    assert!(!page.host.page.pictures.remembered.contains_key(&t));
}

#[test]
fn content_visibility_auto_uses_overflow_clip_margin_until_scroll_container() {
    let mut page = page(MockTransport::default(), "<style>
        .auto { width:100px; height:100px; content-visibility:auto; overflow-clip-margin:10000px }
        .ink { position:relative; top:-2000px; height:2200px; width:10px; background:green }
        </style><div style='height:2000px'></div>
        <div class=auto id=visible><div class=ink></div></div>
        <div class=auto id=clipped style='overflow:hidden'><div class=ink></div></div>");
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    for (name, skips) in [("visible", false), ("clipped", true)] {
        let id = page.host.page.dom.get_element_by_id(page.host.page.doc, name).unwrap();
        let tree = &page.host.paint_tree;
        let paint = tree.find(crate::tree_build::layout_id(id)).unwrap();
        assert!(paint.border_box.y > tree.viewport_scroll.y + tree.viewport.height);
        assert_eq!(paint.style.box_style.skips_contents(), skips, "{name} used layout style");
        let remembered = page.host.page.pictures.remembered[&id];
        assert_eq!(super::RememberedAxes::decode(remembered).offscreen, skips, "{name} viewport intersection");
    }
}

#[test]
fn responsive_iframe_uses_initial_icb_and_measures_at_dcl() {
    let mut mock = MockTransport::default();
    let mut response = RawHttpResponse::new(200, b"<style>*{margin:0}div{height:200vh}</style>
        <meta name=responsive-embedded-sizing content='allow-origins=*'><body><div></div>");
    response.headers.push(("Content-Type".into(), "text/html".into()));
    mock.insert("GET", &Url::parse("https://example.test/frame").unwrap(), response);
    let mut page = page(mock, "<iframe id=f style='border:0;frame-sizing:content-height' src=/frame></iframe>");
    idle(&mut page);
    assert_eq!(eval(&mut page, "[f.offsetHeight,f.contentWindow.innerHeight].join()"), "300,300");
    assert_eq!(eval(&mut page, "f.contentWindow.requestResize(); 'ok'"), "ok");
    assert_eq!(eval(&mut page, "f.offsetHeight"), "300", "repeated measurement reuses the initial ICB");
    eval(&mut page, "f.style.width='400px'; f.contentDocument.querySelector('div').style.height='100vw'; f.contentWindow.requestResize()");
    assert_eq!(eval(&mut page, "f.offsetHeight"), "400");
}

#[test]
fn responsive_iframe_dynamic_meta_and_window_request_resize() {
    let mut page = page(MockTransport::default(), r#"<iframe id=f style="border:0;frame-sizing:content-height" srcdoc="
        <style>*{margin:0}</style><script>
        var m=document.createElement('meta'); document.head.appendChild(m);
        m.name='responsive-embedded-sizing'; m.content=&quot;allow-origins='self'&quot;; m.remove();
        </script><body><div style='height:80px'></div>"></iframe>"#);
    idle(&mut page);
    assert_eq!(eval(&mut page, "f.offsetHeight"), "80", "pre-body reflected attributes latch across removal in srcdoc");
    eval(&mut page, "f.contentDocument.querySelector('div').style.height='120px'");
    assert_eq!(eval(&mut page, "f.offsetHeight"), "80");
    eval(&mut page, "f.contentWindow.requestResize()");
    assert_eq!(eval(&mut page, "f.offsetHeight"), "120");
    assert_eq!(eval(&mut page, "try { window.requestResize(); 'ok' } catch(e) { e.name }"), "NotAllowedError");
    eval(&mut page, "f.style.frameSizing='auto'");
    assert_eq!(eval(&mut page, "typeof f.contentWindow.requestResize()"), "undefined");
    eval(&mut page, r#"f.style.frameSizing='content-height';
        f.srcdoc="<meta name='responsive-embedded-sizing' content='ALLOW-ORIGINS=*'><style>*{margin:0}</style><div style='height:80px'></div>""#);
    idle(&mut page);
    assert_eq!(eval(&mut page, "f.offsetHeight"), "150", "the allow-origins directive is case-sensitive");
}

#[test]
fn responsive_iframe_preserves_size_during_nav_and_clears_on_non_responsive() {
    let mut mock = MockTransport::default();
    let plain = b"<head><script>document.title=String(window.innerHeight)</script></head><body></body>";
    for url in ["https://example.test/plain", "https://other.test/plain"] {
        let mut response = RawHttpResponse::new(200, plain);
        response.headers.push(("Content-Type".into(), "text/html".into()));
        mock.insert("GET", &Url::parse(url).unwrap(), response);
    }
    let mut page = page(mock, "<iframe id=f style='border:0;frame-sizing:content-height'></iframe>");
    for (url, early) in [("https://example.test/plain", "200"), ("https://other.test/plain", "150")] {
        eval(&mut page, "f.srcdoc=\"<meta name=responsive-embedded-sizing content='allow-origins=*'><style>*{margin:0}div{height:200px}</style><div></div>\"");
        idle(&mut page);
        assert_eq!(eval(&mut page, "f.offsetHeight"), "200");
        eval(&mut page, &format!("f.src='{url}'; f.removeAttribute('srcdoc')"));
        // A navigation started after the page load has its own completion.
        // Wait for that response before inspecting the replacement document.
        while page.outstanding > 0 {
            let done = page.worker.recv_timeout(Duration::from_secs(2)).expect("frame navigation response");
            page.turn(Some(done), false, &mut FixedTextMeasurer);
        }
        let id = page.host.page.dom.get_element_by_id(page.host.page.doc, "f").unwrap();
        let doc = page.host.frames.by_iframe[&id].doc;
        let title = page.host.page.dom.descendants(doc).find(|&n| page.host.page.dom.element_data(n).is_some_and(|e| e.is_html("title")));
        assert_eq!(title.map(|n| page.host.page.dom.text_content(n)).as_deref(), Some(early), "viewport read in the new head at {url}");
        assert_eq!(eval(&mut page, "f.offsetHeight"), "150", "plain document clears the old natural size");
    }
}

#[test]
fn scoped_keyframe_rules_filter_declarations_and_follow_edits() {
    let mut p = page(MockTransport::default(), "<style>@scope (:root){@keyframes k{to{opacity:.5;animation-name:no;color:red!important}}}</style>");
    let js = "let k=document.styleSheets[0].cssRules[0].cssRules[0], list=k.cssRules, f=list[0], s=f.style;
        let correct=k instanceof CSSKeyframesRule && f instanceof CSSKeyframeRule && k.name==='k' && f.keyText==='100%'
            && s.opacity==='0.5' && !s.animationName && !s.color;
        s.cssText='opacity:0.25;animation-duration:1s;animation-timing-function:linear';
        s.setProperty('opacity','1','important'); s.setProperty('animation-name','no');
        correct &&= s.opacity==='0.25' && !s.animationDuration && !s.animationName && s.animationTimingFunction==='linear';
        k.appendRule('to { left: 2px }'); correct &&= list.length===2 && k.findRule('100%')===list[1];
        k.deleteRule('to'); f.keyText='from,50%'; k.name='m';
        correct && list.length===1 && k.name==='m' && k.findRule('0%, 50%')===f && k.findRule('to')===null";
    assert_eq!(eval(&mut p, js), "true");
}
