//! Repeatable long-HTML-document scroll, paint, and hit-test benchmark & correctness suite.
//!
//! Models real-world long documents (thousands of elements spanning 50,000+ px height with
//! paragraphs, bordered cards, collapsed-border tables, `:hover` links, `position: sticky`
//! headers, `position: fixed` toolbars, and offscreen `opacity < 1` elements).
#![forbid(unsafe_code)]

use makepad_web_paint::{build_display_list, hit_test, rasterize_display_list};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{
    DisplayList, FixedTextMeasurer, PageCommand, PageEvent, Point, Size, WebInputEvent,
};
use std::time::Instant;

fn generate_long_html(sections: usize, with_hover: bool, with_sticky_fixed: bool) -> String {
    let mut html = String::with_capacity(sections * 380 + 2048);
    html.push_str("<!doctype html><html><head><style>");
    html.push_str(
        "body{margin:0;font-family:sans-serif;background:#ffffff;color:#1f2328}\
         .toolbar{position:fixed;top:0;left:0;right:0;height:44px;background:#24292f;color:#fff;padding:10px 16px;z-index:10}\
         .content{padding-top:52px;width:1000px;margin:0 auto}\
         .section{margin:12px 0;border:1px solid #d0d7de;border-radius:6px;background:#f6f8fa;padding:12px}\
         .sec-head{background:#eaeef2;padding:6px 10px;font-weight:bold;border-bottom:1px solid #d0d7de}\
         .badge{opacity:0.75;background:#ddf4ff;color:#0969da;padding:2px 6px;border-radius:4px;display:inline-block}\
         p{margin:6px 0;line-height:20px}\
         table{width:100%;border-collapse:collapse;margin-top:6px}\
         td{border:1px solid #d0d7de;padding:4px 8px}",
    );
    if with_sticky_fixed {
        html.push_str(".sec-head{position:sticky;top:44px}");
    }
    if with_hover {
        html.push_str("a:hover{color:#cf222e;text-decoration:underline}.btn:hover{background:#d0d7de}");
    }
    html.push_str("</style></head><body>");
    if with_sticky_fixed {
        html.push_str("<div class=toolbar>Pure-Rust Browser Perf Benchmark Toolbar</div>");
    }
    html.push_str("<div class=content>");
    for i in 0..sections {
        html.push_str("<div class=section id=s");
        html.push_str(&i.to_string());
        html.push_str("><div class=sec-head>Section ");
        html.push_str(&i.to_string());
        html.push_str(" <span class=badge>tag-");
        html.push_str(&(i % 16).to_string());
        html.push_str("</span></div><p>Paragraph text for section ");
        html.push_str(&i.to_string());
        html.push_str(" with a <a href=\"#s");
        html.push_str(&((i + 1) % sections).to_string());
        html.push_str("\">link target</a> and enough body words to wrap cleanly across multiple lines inside the document container.</p>");
        html.push_str("<table><tr><td>Row ");
        html.push_str(&i.to_string());
        html.push_str("A</td><td>Metric ");
        html.push_str(&(i * 7).to_string());
        html.push_str("</td><td>Status OK</td></tr><tr><td>Row ");
        html.push_str(&i.to_string());
        html.push_str("B</td><td>Delta ");
        html.push_str(&(i * 3).to_string());
        html.push_str("</td><td>Verified</td></tr></table></div>");
    }
    html.push_str("</div></body></html>");
    html
}

fn last_frame(events: &[RuntimeEvent]) -> Option<&DisplayList> {
    events.iter().rev().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::Frame(list)) => Some(list),
        _ => None,
    })
}

#[test]
fn benchmark_long_html_document_scroll_and_hit_test() {
    // 400 sections => ~6,400 DOM nodes, ~6,000+ layout boxes, ~75,000+ px tall document.
    let sections = 400;
    let viewport = Size::new(1280.0, 800.0);

    for (label, with_hover, with_sticky_fixed) in [
        ("plain_no_hover", false, false),
        ("hover_and_sticky_fixed", true, true),
    ] {
        let html = generate_long_html(sections, with_hover, with_sticky_fixed);
        let config = RuntimeConfig { enable_js: false, ..RuntimeConfig::default() };
        let mut session = PageSession::new(viewport, config);

        let t_load = Instant::now();
        let events = session.handle_command(
            PageCommand::LoadHtml { base_url: "https://bench.test/long".into(), html },
            &mut FixedTextMeasurer,
        );
        let load_ms = t_load.elapsed().as_secs_f64() * 1000.0;

        let initial_frame = last_frame(&events).expect("initial frame emitted");
        let content_h = session.paint_tree().content_size.height;
        let dom_nodes = session.dom().node_count();
        let layout_boxes = session.paint_tree().nodes.len();
        let full_doc_items = build_display_list(session.paint_tree(), viewport).items.len();
        let initial_emitted_items = initial_frame.items.len();
        assert!(content_h > 50_000.0, "expected tall document >50k px, got {content_h}");

        // Place pointer inside viewport on a paragraph so wheel scrolling passes paragraphs under cursor.
        let _ = session.handle_command(
            PageCommand::Input(WebInputEvent::MouseMove { x: 400.0, y: 300.0 }),
            &mut FixedTextMeasurer,
        );

        // 1. 40 wheel scroll ticks (each scrolling 120 px down, total 4,800 px).
        let wheel_steps = 40usize;
        let mut wheel_emitted_total = 0usize;
        let mut wheel_frames = 0usize;
        let t_wheel = Instant::now();
        for _ in 0..wheel_steps {
            let ev = session.handle_command(
                PageCommand::Input(WebInputEvent::Wheel { x: 400.0, y: 300.0, dx: 0.0, dy: 120.0 }),
                &mut FixedTextMeasurer,
            );
            if let Some(frame) = last_frame(&ev) {
                wheel_emitted_total += frame.items.len();
                wheel_frames += 1;
            }
        }
        let wheel_total_ms = t_wheel.elapsed().as_secs_f64() * 1000.0;
        let wheel_per_frame_ms = wheel_total_ms / wheel_steps as f64;
        assert!(wheel_frames == wheel_steps, "each wheel tick produces a frame");

        // 2. 40 scrollbar drags across the whole 75,000+ px document.
        let drag_steps = 40usize;
        let max_scroll = (content_h - viewport.height).max(0.0);
        let mut drag_emitted_total = 0usize;
        let t_drag = Instant::now();
        for step in 0..drag_steps {
            let y = max_scroll * ((step + 1) as f32 / drag_steps as f32);
            let ev = session.scroll_viewport_to(0.0, y, &mut FixedTextMeasurer);
            if let Some(frame) = last_frame(&ev) {
                drag_emitted_total += frame.items.len();
            }
        }
        let drag_total_ms = t_drag.elapsed().as_secs_f64() * 1000.0;
        let drag_per_frame_ms = drag_total_ms / drag_steps as f64;

        // 3. 40 MouseMove events at different viewport coordinates.
        let t_move = Instant::now();
        for step in 0..40usize {
            let y = 80.0 + ((step * 17) % 680) as f32;
            let _ = session.handle_command(
                PageCommand::Input(WebInputEvent::MouseMove { x: 420.0, y }),
                &mut FixedTextMeasurer,
            );
        }
        let move_per_event_ms = t_move.elapsed().as_secs_f64() * 1000.0 / 40.0;

        // 4. Direct paint_tree hit_test (baseline reference).
        let t_hit = Instant::now();
        let mut hits = 0usize;
        for step in 0..20usize {
            let y = 80.0 + (step as f32) * 30.0;
            if hit_test(session.paint_tree(), Point::new(420.0, y)).is_some() {
                hits += 1;
            }
        }
        let hit_per_call_ms = t_hit.elapsed().as_secs_f64() * 1000.0 / 20.0;
        assert!(hits > 0);

        // Sanity-check that rasterizing the current session display list matches full build_display_list.
        let small_vp = Size::new(320.0, 200.0);
        let mut full_ref = build_display_list(session.paint_tree(), viewport);
        full_ref.viewport = small_vp;
        let mut cur_list = session.display_list().expect("session display list").clone();
        cur_list.viewport = small_vp;
        let fb_ref = rasterize_display_list(&full_ref, &Default::default());
        let fb_cur = rasterize_display_list(&cur_list, &Default::default());
        assert_eq!(fb_ref.rgba, fb_cur.rgba, "{label}: windowed frame must match full document pixel-for-pixel");

        eprintln!(
            "LONG_DOC_BENCH[{label}] dom={dom_nodes} boxes={layout_boxes} height={content_h:.0}px \
             full_doc_items={full_doc_items} init_items={initial_emitted_items} \
             avg_wheel_items={} avg_drag_items={} \
             load_ms={load_ms:.2} wheel_frame_ms={wheel_per_frame_ms:.3} \
             drag_frame_ms={drag_per_frame_ms:.3} mousemove_ms={move_per_event_ms:.3} \
             raw_hit_ms={hit_per_call_ms:.3}",
            wheel_emitted_total / wheel_steps,
            drag_emitted_total / drag_steps,
        );
    }
}

fn eval_ok(session: &mut PageSession, id: u64, source: String) {
    let events = session.handle_command(PageCommand::EvalJs { id, source }, &mut FixedTextMeasurer);
    let ok = events.iter().any(|e| matches!(e, RuntimeEvent::Page(PageEvent::EvalResult { ok: true, .. })));
    assert!(ok, "script {id} must evaluate");
}

/// Slice 2 micro-measurements: incremental JS DOM mutations (class toggle, text update)
/// and 100 small in-overscan wheel scroll frames on the 400-section document.
#[test]
fn benchmark_dom_class_toggle_and_scroll_100_frames() {
    let sections = 400;
    let viewport = Size::new(1280.0, 800.0);
    let html = generate_long_html(sections, false, false);
    let mut session = PageSession::new(viewport, RuntimeConfig::default());
    let _ = session.handle_command(
        PageCommand::LoadHtml { base_url: "https://bench.test/toggle".into(), html },
        &mut FixedTextMeasurer,
    );
    eval_ok(&mut session, 0, "document.body.offsetHeight".into());

    let toggles = 40u64;
    let t_toggle = Instant::now();
    for i in 0..toggles {
        let id = (i * 7) % sections as u64;
        eval_ok(&mut session, 1 + i, format!("document.getElementById('s{id}').classList.toggle('hot'); 1"));
    }
    let toggle_ms = t_toggle.elapsed().as_secs_f64() * 1000.0 / toggles as f64;

    let t_text = Instant::now();
    for i in 0..toggles {
        let id = (i * 11) % sections as u64;
        eval_ok(&mut session, 100 + i, format!("document.getElementById('s{id}').firstChild.firstChild.data = 'Edited {i} '; 1"));
    }
    let text_ms = t_text.elapsed().as_secs_f64() * 1000.0 / toggles as f64;

    let _ = session.handle_command(
        PageCommand::Input(WebInputEvent::MouseMove { x: 400.0, y: 300.0 }),
        &mut FixedTextMeasurer,
    );
    let mut frames = 0usize;
    let t_scroll = Instant::now();
    for _ in 0..100 {
        let ev = session.handle_command(
            PageCommand::Input(WebInputEvent::Wheel { x: 400.0, y: 300.0, dx: 0.0, dy: 6.0 }),
            &mut FixedTextMeasurer,
        );
        frames += usize::from(last_frame(&ev).is_some());
    }
    let scroll_100_ms = t_scroll.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(frames, 100, "each in-overscan wheel tick emits one frame");
    let scroll_y = session.paint_tree().viewport_scroll.y;
    assert!((scroll_y - 600.0).abs() < 0.5, "100 ticks of 6 px scroll 600 px, got {scroll_y}");
    let list = session.display_list().expect("session display list");
    let mut full = build_display_list(session.paint_tree(), viewport);
    full.viewport = Size::new(320.0, 200.0);
    let mut cur = list.clone();
    cur.viewport = full.viewport;
    assert_eq!(
        rasterize_display_list(&full, &Default::default()).rgba,
        rasterize_display_list(&cur, &Default::default()).rgba,
        "shifted frame must match the full document pixel-for-pixel"
    );

    eprintln!(
        "LONG_DOC_BENCH[slice2] dom={} dom_class_toggle_ms={toggle_ms:.3} dom_text_update_ms={text_ms:.3} \
         scroll_100_frames_ms={scroll_100_ms:.3}",
        session.dom().node_count(),
    );
}

#[test]
fn hover_fast_path_paint_only_and_layout_fallback_match_exactly() {
    use makepad_web_types::{Color, DisplayItem};
    let html = r##"<!doctype html><html><head><style>
        body { margin: 0; }
        .card { width: 200px; height: 40px; background: #eeeeee; }
        .card:hover { background: #112233; }
        a { color: #0000ee; text-decoration: none; }
        a:hover { color: #cc0000; text-decoration: underline; }
        .grow { width: 100px; height: 30px; background: #00aa00; }
        .grow:hover { width: 180px; }
    </style></head><body>
        <div class="card"><a href="#x">HoverLink</a></div>
        <div class="grow">GrowBox</div>
    </body></html>"##.to_string();
    let viewport = Size::new(400.0, 200.0);
    let config = RuntimeConfig { enable_js: false, ..RuntimeConfig::default() };
    let mut session = PageSession::new(viewport, config);
    let _ = session.handle_command(
        PageCommand::LoadHtml { base_url: "https://bench.test/hover".into(), html },
        &mut FixedTextMeasurer,
    );

    // 1. Hover `.card` + `<a>` (paint-only fast path).
    let _ = session.handle_command(
        PageCommand::Input(WebInputEvent::MouseMove { x: 20.0, y: 10.0 }),
        &mut FixedTextMeasurer,
    );
    let list = session.display_list().expect("hovered frame");
    assert!(
        list.items.iter().any(|it| matches!(it, DisplayItem::FillRect { color, .. } if *color == Color::rgb(0x11, 0x22, 0x33))),
        "paint-only hover must update .card background"
    );
    assert!(
        list.items.iter().any(|it| matches!(it, DisplayItem::TextRun { text, color, decoration, .. }
            if text.contains("HoverLink") && *color == Color::rgb(0xcc, 0x00, 0x00) && decoration.underline)),
        "paint-only hover must update a:hover text color and underline"
    );
    // Pixel-exact against full walk.
    let fb_win = rasterize_display_list(list, &Default::default());
    let fb_full = rasterize_display_list(&build_display_list(session.paint_tree(), viewport), &Default::default());
    assert_eq!(fb_win.rgba, fb_full.rgba);

    // 2. Move onto `.grow` (layout-changing hover must fall back to full relayout!).
    let _ = session.handle_command(
        PageCommand::Input(WebInputEvent::MouseMove { x: 20.0, y: 55.0 }),
        &mut FixedTextMeasurer,
    );
    let list2 = session.display_list().expect("grow hovered frame");
    assert!(
        list2.items.iter().any(|it| matches!(it, DisplayItem::FillRect { rect, color, .. }
            if *color == Color::rgb(0x00, 0xaa, 0x00) && (rect.width - 180.0).abs() < 0.5)),
        "layout-changing :hover must fall back to relayout and widen .grow to 180px"
    );
    assert!(
        !list2.items.iter().any(|it| matches!(it, DisplayItem::FillRect { color, .. } if *color == Color::rgb(0x11, 0x22, 0x33))),
        "unhovered .card must restore original background"
    );
}
