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
fn video_and_canvas_bitmap_updates_keep_geometry_local() {
    let mut p = page(MockTransport::default(), "<!doctype html>
        <style>canvas,video{display:block;width:120px;height:60px}</style>
        <main><video id=v></video><canvas id=c width=4 height=4></canvas></main><p>below</p>");
    idle(&mut p);
    let work = |p: &PageSession| (p.host.page.full_restyles, p.host.page.work.boxes_laid_out);
    let before = work(&p);
    eval(&mut p, "var ctx=c.getContext('2d');ctx.fillStyle='red';ctx.fillRect(0,0,4,4)");
    assert_eq!(eval(&mut p, "ctx.getImageData(0,0,1,1).data[3]"), "255");
    assert_eq!(eval(&mut p, "c.width=c.width;ctx.getImageData(0,0,1,1).data[3]"), "0");
    for w in [40, 50, 60] {
        let js = format!("c.width=v.width={w};[c.width,v.width,c.offsetWidth,v.offsetWidth].join()");
        assert_eq!(eval(&mut p, &js), format!("{w},{w},120,120"));
        assert_eq!(work(&p), before, "only the bitmap and the fixed-size media boxes changed");
    }
    assert_eq!(eval(&mut p, "c.style.width='auto';c.width=74;c.offsetWidth"), "1110");
    assert_eq!(eval(&mut p, "c.style.height='auto';c.offsetWidth"), "74");
    assert_eq!(eval(&mut p, "v.style.removeProperty('width');v.style.width='128px';v.offsetWidth"), "128");
}

#[test]
fn offscreen_resize_updates_intrinsic_size_even_when_attributes_already_match() {
    let mut p = page(MockTransport::default(), "<!doctype html><canvas id=c width=40 height=10></canvas>");
    idle(&mut p);
    assert_eq!(eval(&mut p, "
        const off = c.transferControlToOffscreen();
        c.setAttribute('width', '90');
        c.setAttribute('height', '20');
        const sizes = [c.offsetWidth, c.offsetHeight];
        off.width = 90;
        off.height = 20;
        sizes.concat(c.offsetWidth, c.offsetHeight).join()"), "40,10,90,20");
}

#[test]
fn reattached_shadow_tree_refreshes_detached_width_and_type_hints() {
    let mut p = page(MockTransport::default(), "<!doctype html><div></div>");
    idle(&mut p);
    assert_eq!(eval(&mut p, "
        const host = document.querySelector('div');
        const root = host.attachShadow({mode:'open'});
        root.innerHTML = '<video width=80 height=40></video><input width=92>';
        const video = root.querySelector('video'), input = root.querySelector('input');
        const widths = [video.offsetWidth];
        host.remove();
        video.width = 137;
        document.body.append(host);
        widths.push(video.offsetWidth);
        host.remove();
        input.setAttribute('type', 'image');
        document.body.append(host);
        widths.push(input.offsetWidth);
        widths.join()"), "80,137,92");
}

#[test]
fn resize_reuses_unaffected_cascade_and_refreshes_units_and_media_in_both_trees() {
    let mut p = page(MockTransport::default(), "<!doctype html><style>
        #fixed { width: 18px } #box { --w: 25vw } #child { width:var(--w) }
        #mq { width:10px } @media (min-width:800px) { #mq { width:82px } #mq::before { content:'x' } }
        </style><div id=fixed></div><div id=box><div id=child></div></div><div id=mq></div>
        <div id=attr style='width:10vh'></div><div id=mount></div>
        <script>mount.attachShadow({mode:'open'}).innerHTML =
        '<style>b {display:block;width:20vw} @media(min-width:800px){b{width:7px}}</style><b></b>'</script>");
    idle(&mut p);
    let id = p.host.page.dom.get_element_by_id(p.host.page.doc, "fixed").unwrap();
    let saved = p.host.styles.elements.get_arc(&id).unwrap().clone();
    for (width, height, expected) in [(760., 400., "18,190,10,40,152"), (820., 510., "18,205,82,51,7"),
        (700., 500., "18,175,10,50,140")] {
        p.resize(width, height, 1.);
        p.flush(&mut FixedTextMeasurer, &mut Vec::new());
        assert!(std::sync::Arc::ptr_eq(&saved, p.host.styles.elements.get_arc(&id).unwrap()));
        assert_eq!(eval(&mut p, "[fixed,child,mq,attr,mount.shadowRoot.querySelector('b')].map(e=>e.offsetWidth).join()"), expected);
        let mq = p.host.page.dom.get_element_by_id(p.host.page.doc, "mq").unwrap();
        assert_eq!(p.host.styles.before.contains_key(&mq), width >= 800.);
    }
}

#[test]
fn viewport_reuse_keeps_stable_children_and_replaces_changed_inputs() {
    let mut p = page(MockTransport::default(), "<!doctype html><style>
        body { margin:0 } main { width:240px } article { display:flow-root }
        #slider { --size:10vw } #meter { height:var(--size) }
        @media(min-width:800px) { article::before { content:'caption'; display:block; height:12px } }
        </style><main><aside id=stable>stable</aside><section id=slider><article id=meter></article></section></main>");
    idle(&mut p);
    let stable = p.host.page.dom.get_element_by_id(p.host.page.doc, "stable").unwrap();
    let meter = p.host.page.dom.get_element_by_id(p.host.page.doc, "meter").unwrap();
    for (width, height) in [(760., 76.), (820., 82.), (680., 68.)] {
        p.resize(width, 420., 1.);
        p.host.prepare_style_only();
        assert!(p.host.dirty.layout_pending());
        p.flush(&mut FixedTextMeasurer, &mut Vec::new());
        assert!(p.host.page.layout_reuse.as_ref().unwrap().cache.reused(crate::tree_build::layout_id(stable)));
        assert_eq!(p.paint_tree().find(crate::tree_build::layout_id(meter)).unwrap().border_box.height, height);
        assert_eq!(p.host.pseudo_boxes.contains_key(&meter), width >= 800.);
    }
    p.resize(720., 400., 1.);
    p.host.dirty.layout = true;
    p.flush(&mut FixedTextMeasurer, &mut Vec::new());
    assert!(!p.host.page.layout_reuse.as_ref().unwrap().cache.reused(crate::tree_build::layout_id(stable)));
}

#[test]
fn top_level_media_callbacks_can_edit_before_the_first_resize_layout() {
    let mut p = page(MockTransport::default(), "<!doctype html><div id=box></div><script>
        var a = matchMedia('(min-width:800px)'), b = matchMedia('(min-width:800px)'), changes = '';
        a.onchange = e => {
            changes += 'a' + e.matches;
            b.onchange = e => { changes += 'b' + e.matches; box.style.width = '200px'; };
        };
        </script>");
    idle(&mut p);
    let before = p.host.page.full_layouts;
    p.resize(900., 400., 1.);
    p.notify_media(&mut Vec::new());
    assert_eq!(p.host.page.full_layouts, before);
    p.flush(&mut FixedTextMeasurer, &mut Vec::new());
    assert_eq!(eval(&mut p, "changes + box.offsetWidth"), "atruebtrue200");
}

#[test]
fn pending_resizes_compare_to_the_last_cascade_and_obey_other_invalidations() {
    let mut p = page(MockTransport::default(), "<!doctype html><style>
        div{width:10px}@media (min-width:800px){div{width:70px}} @media(prefers-color-scheme:dark){div{width:40px}}
        </style><div id=box></div>");
    idle(&mut p);
    p.resize(900., 400., 1.);
    p.resize(920., 400., 1.);
    p.flush(&mut FixedTextMeasurer, &mut Vec::new());
    assert_eq!(eval(&mut p, "box.offsetWidth"), "70");
    p.resize(940., 400., 1.);
    p.host.dark_mode = true;
    p.host.dirty.style = true;
    p.flush(&mut FixedTextMeasurer, &mut Vec::new());
    assert_eq!(eval(&mut p, "box.offsetWidth"), "40");
}

#[test]
fn resize_observer_changes_reach_the_first_frame_with_continuous_raf() {
    use makepad_web_types::{Color, DisplayItem};
    let mut page = PageSession::with_transport(Size::new(700., 500.), Default::default(), MockTransport::default());
    let initial = page.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.test/".into(),
        html: "<body style='height:1200px'><div id=box style='width:90px'><div id=kid style='width:5px;height:20px;background:red'></div></div>
            <script>
            function tick() { box.style.width = '100px'; requestAnimationFrame(tick); }
            requestAnimationFrame(tick);
            new ResizeObserver(([e]) => { kid.style.width = e.contentRect.width + 'px'; }).observe(box);
            new IntersectionObserver(() => {}).observe(box);
            </script>".into(),
    }, &mut FixedTextMeasurer);
    assert!(page.has_pending_raf() && page.host.intersection_pending);
    assert_ne!(page.next_wakeup(), Some(Duration::ZERO), "the page waits for its display turn, never in a loop");
    assert!(!initial.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::Frame(_)) | RuntimeEvent::Resource(_))));
    let events = page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(matches!(events.first(), Some(RuntimeEvent::Resource(crate::ResourceOp::Clear))));
    let list = events.iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::Frame(list)) => Some(list),
        _ => None,
    }).expect("a queued next rAF must not keep holding the frame");
    assert!(list.items.iter().any(|item| matches!(item, DisplayItem::FillRect { rect, color, .. }
        if *color == Color::rgb(255, 0, 0) && rect.width == 100.)));
    assert!(!page.host.resize_pending);
    eval(&mut page, "window.scrollTo(0, 100)");
    page.handle_command(PageCommand::Reload, &mut FixedTextMeasurer);
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(page.paint_tree().viewport_scroll.y, 100., "scroll restore survives the held frame");
    page.set_visibility(false, &mut FixedTextMeasurer);
    let hidden = page.handle_command(PageCommand::Reload, &mut FixedTextMeasurer);
    assert!(hidden.iter().any(|e| matches!(e, RuntimeEvent::Resource(crate::ResourceOp::Clear))));
    assert_eq!(eval(&mut page, "[document.hidden, kid.offsetWidth].join()"), "true,90");
}

#[test]
fn resize_observer_depth_defers_self_resize_but_delivers_descendants() {
    let mut page = page(MockTransport::default(), "<div id=box style='width:10px'></div><script>
        var seen = [], errors = [], leaf = box, detail;
        for (let i=0; i<10; i++) leaf = leaf.appendChild(document.createElement('div'));
        window.addEventListener('error', e => {
            errors.push(e.message);
            detail = [e.error === null, e.filename, e.lineno, e.colno, e.isTrusted, e.cancelable];
            e.preventDefault();
        });
        new ResizeObserver(([e], ro) => {
            seen.push(e.contentRect.width);
            if (seen.length === 1) box.style.width = '20px';
            if (e.target.firstElementChild) ro.observe(e.target.firstElementChild);
        }).observe(box);
        </script>");
    assert!(page.host.resize_pending && page.has_pending_raf());
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!page.host.resize_pending);
    assert_eq!(eval(&mut page, "errors.join()"), "ResizeObserver loop completed with undelivered notifications.");
    assert_eq!(eval(&mut page, "detail.join()"), "true,,0,0,true,true");
    assert_eq!(eval(&mut page, "seen.join()"), "10,20,20,20,20,20,20,20,20,20,20,20");
}

#[test]
fn resize_loop_reports_to_console_without_throwing_in_script() {
    let mut page = PageSession::with_transport(Size::new(700., 500.), Default::default(), MockTransport::default());
    let events = page.handle_command(PageCommand::LoadHtml {
        base_url: "https://example.test/".into(),
        html: "<div id=box style='width:10px'></div><script>
            new ResizeObserver(() => box.style.width = '20px').observe(box);
        </script>".into(),
    }, &mut FixedTextMeasurer);
    assert_eq!(events.iter().filter(|e| matches!(e, RuntimeEvent::Page(PageEvent::Console { level: 3, message })
        if message == "ResizeObserver loop completed with undelivered notifications.")).count(), 1);
    assert_eq!(page.host.js_errors, 0);
    assert_eq!(page.host.events.exceptions_reported, 0);
    assert_eq!(eval(&mut page, "reportError('from script'); 42"), "42");
    assert_eq!(page.host.js_errors, 1);
    assert_eq!(page.host.events.exceptions_reported, 1);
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
        assert_eq!(remembered.skipped, Some(skips), "{name} viewport intersection");
    }
}

#[test]
fn skipped_contents_keep_layout_but_skip_paint_and_hit_testing() {
    use makepad_web_types::{Color, DisplayItem, Point, WebInputEvent};
    let mut page = page(MockTransport::default(), "<style>body{margin:0}\
        .cv{width:100px;contain-intrinsic-size:auto 100px auto 40px}.kid{height:60px;background:rgb(255,0,0)}</style>\
        <div id=hidden class=cv style='content-visibility:hidden'><div id=hk class=kid></div></div>\
        <div id=far class=cv style='content-visibility:auto'><div id=fk class=kid tabindex=0></div></div>");
    page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "[hidden.offsetHeight, far.offsetHeight].join()"), "40,60");
    eval(&mut page, "var s = document.createElement('div'); s.style.height = '2000px'; document.body.insertBefore(s, far)");
    for _ in 0..2 { page.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    assert_eq!(eval(&mut page, "far.offsetHeight"), "60", "off-screen auto keeps the remembered size");
    let dom = |page: &PageSession, id| page.host.page.dom.get_element_by_id(page.host.page.doc, id).unwrap();
    let [hidden, far, hk, fk] = ["hidden", "far", "hk", "fk"].map(|id| crate::tree_build::layout_id(dom(&page, id)));
    let tree = &page.host.paint_tree;
    for (id, kid) in [(hidden, hk), (far, fk)] {
        assert!(tree.find(id).unwrap().style.box_style.skips_contents());
        // Skipped `auto` contents stay focusable, and focus order needs their boxes.
        assert!(tree.find(kid).is_some(), "skipped contents keep their layout");
    }
    let red = Color::rgb(255, 0, 0);
    let list = makepad_web_paint::build_display_list(tree, tree.viewport);
    assert!(!list.items.iter().any(|i| matches!(i, DisplayItem::FillRect { color, .. } if *color == red)));
    let at = Point::new(50., 20.);
    let indexed = makepad_web_paint::hit_test_indexed(tree, &makepad_web_paint::PaintIndex::build(tree), at);
    assert_eq!((makepad_web_paint::hit_test(tree, at).map(|h| h.node), indexed.map(|h| h.node)), (Some(hidden), Some(hidden)));
    assert_eq!(eval(&mut page, "document.elementFromPoint(50, 20).id"), "hidden");
    let (key, code) = ("Tab".to_string(), "Tab".to_string());
    page.handle_command(PageCommand::Input(WebInputEvent::KeyDown { key, code, shift: false, ctrl: false, alt: false, meta: false }),
        &mut FixedTextMeasurer);
    assert_eq!(eval(&mut page, "document.activeElement.id"), "fk", "Tab reaches off-screen auto contents");
}

#[test]
fn hidden_iframes_wait_for_a_viewport_across_geometry_reads() {
    let mut page = page(MockTransport::default(), r#"<div id=track style="width:100px"></div>
        <iframe id=outer style="display:none" srcdoc="<iframe id=inner srcdoc='<body></body>'></iframe>"></iframe>
        <iframe id=zero style="width:0" srcdoc="<body></body>"></iframe>"#);
    assert_eq!(eval(&mut page, "
        const child = outer.contentDocument.getElementById('inner').contentDocument.body;
        child.style.width = '83px';
        zero.contentDocument.body.style.width = '57px';
        track.offsetWidth"), "100");
    page.devtools_start_perf_recording();
    assert_eq!(eval(&mut page, "
        let sum = 0;
        for (let i = 0; i < 300; ++i) sum += track.getBoundingClientRect().width;
        sum"), "30000");
    let trace = page.devtools_stop_perf_recording();
    let forced = trace.frames.iter().map(|f| u32::from(f.forced_sync_layouts)).sum::<u32>()
        + u32::from(page.host.sub.devtools.frame_accum.forced_sync_layouts);
    assert_eq!(forced, 0, "inactive viewports cannot be laid out by a geometry read");
    assert!(!page.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(eval(&mut page, "
        outer.style.display = 'block';
        zero.style.width = '120px';
        [child.offsetWidth, zero.contentDocument.body.offsetWidth].join(',')"), "83,57");
}

#[test]
fn iframe_gains_a_viewport_after_a_local_flex_layout() {
    let mut page = page(MockTransport::default(), r#"<style>
        #row { display:flex; width:250px; height:60px; }
        #left { flex:none; width:250px; }
        iframe { flex:1 1 0; min-width:0; border:0; height:60px; }
        </style>
        <div id=row><div id=left></div><iframe id=right srcdoc="<style>body{margin:0}</style><body></body>"></iframe></div>"#);
    assert_eq!(eval(&mut page, "right.offsetWidth"), "0");
    page.devtools_start_perf_recording();
    assert_eq!(eval(&mut page, "
        left.style.width = '90px';
        [right.offsetWidth, right.contentDocument.body.offsetWidth].join(',')"), "160,160");
    let trace = page.devtools_stop_perf_recording();
    let full = trace.frames.iter().map(|f| u32::from(f.layout_passes)).sum::<u32>()
        + u32::from(page.host.sub.devtools.frame_accum.layout_passes);
    assert_eq!(full, 0, "the resized row was laid out locally");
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

#[test]
fn upgrade_scans_look_only_at_undefined_custom_elements() {
    let mut p = page(MockTransport::default(), "<main id=m></main><x-later id=l></x-later><script>
        m.innerHTML = '<div><span>t</span></div>'.repeat(2000);
        customElements.define('x-up', class extends HTMLElement { connectedCallback() { this.title = 'up'; } });
        </script>");
    idle(&mut p);
    let scanned = |p: &PageSession| p.host.custom_elements.scanned_candidates;
    let before = scanned(&p);
    for i in 0..20 {
        eval(&mut p, &format!("m.firstChild.title = {i}; m.lastChild.textContent = {i}; m.append(document.createElement('p'))"));
    }
    assert_eq!(scanned(&p), before, "edits that bring no undefined custom element need no upgrade scan");
    eval(&mut p, "m.insertAdjacentHTML('beforeend', '<x-up id=a></x-up><section><x-up id=b></x-up></section>')");
    assert_eq!(eval(&mut p, "[a.title, b.title, l.matches(':defined')].join()"), "up,up,false");
    eval(&mut p, "customElements.define('x-later', class extends HTMLElement { constructor() { super(); this.title = 'late'; } })");
    assert_eq!(eval(&mut p, "[l.title, l.matches(':defined')].join()"), "late,true");
    assert!(scanned(&p) - before <= 12, "the scans looked at {} elements of a 4,000-element page", scanned(&p) - before);
}
