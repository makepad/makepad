#![forbid(unsafe_code)]

use super::*;
use crate::hover_fast::tests::{by_id, page};
use crate::PageSession;
use makepad_web_layout::{compute_layout, LineItem};
use makepad_web_types::Rect;
use std::time::{Duration, Instant};

/// Independent reference pass, including the same input building and text recording.
fn fresh(h: &mut WebHost, cache: &mut TextMeasureCache, inner: &mut dyn TextMeasurer) -> PaintableTree {
    let mut measurer = RecordingMeasurer { cache, inner };
    let built = h.with_tagged_filters(|h| crate::tree_build::build_input(h.page.doc, BuildContext {
        dom: &h.page.dom, styles: &h.styles, url: h.active_doc_url(), pictures: &h.page.pictures, shadow: &h.shadow,
        selected: &h.attrs.option_selected, focus: h.input.focus, caret: h.input.caret, measurer: &mut measurer,
    }));
    compute_layout(built.root.as_ref().unwrap(), h.viewport, &mut measurer)
}

fn same_tree(actual: &PaintableTree, expected: &PaintableTree) {
    let bits = |r: Rect| [r.x, r.y, r.width, r.height].map(f32::to_bits);
    assert_eq!(actual.nodes.len(), expected.nodes.len());
    for (a, b) in actual.nodes.iter().zip(&expected.nodes) {
        assert_eq!(a, b, "box {:?}", a.id);
        let bounds = |n: &makepad_web_layout::PaintNode|
            [n.border_box, n.padding_box, n.content_box, n.overflow_rect].map(bits);
        assert_eq!(bounds(a), bounds(b));
        for (x, y) in a.lines.iter().zip(&b.lines) {
            assert_eq!(bits(x.rect), bits(y.rect));
            assert_eq!(x.baseline.to_bits(), y.baseline.to_bits());
            for (p, q) in x.items.iter().zip(&y.items) {
                match (p, q) {
                    (LineItem::Text(p), LineItem::Text(q)) => assert_eq!(bits(p.rect), bits(q.rect)),
                    (LineItem::InlineBox { rect: p, .. }, LineItem::InlineBox { rect: q, .. }) =>
                        assert_eq!(bits(*p), bits(*q)),
                    _ => {}
                }
            }
        }
    }
    assert_eq!(actual, expected);
}

#[track_caller]
fn check(p: &mut PageSession, measurer: &mut dyn TextMeasurer, reused: bool) {
    p.host.flush_layout(measurer);
    let expected = fresh(&mut p.host, &mut Default::default(), measurer);
    same_tree(p.paint_tree(), &expected);
    let list = |t: &PaintableTree| makepad_web_paint::build_display_list(t, t.viewport);
    assert_eq!(list(p.paint_tree()), list(&expected));
    let cache = &p.host.page.layout_reuse.as_ref().expect("full pass").cache;
    let stable = layout_id(by_id(p, "stable"));
    assert_eq!(cache.reused(stable), reused, "eligible={} hits={} restyles={} boxes={}",
        cache.contains(stable), cache.hits(), p.host.page.full_restyles, expected.nodes.len());
}

#[test]
fn layout_reuse_tracks_mutations_and_global_invalidations() {
    // The grid determines the menu's size, so a local splice cannot place it.
    let mut p = page("<!doctype html><style id=css>main{display:grid} section{display:flow-root}
        a:hover{color:red;background:yellow;text-decoration:overline}</style>
        <main><div id=menu>query</div></main><section><a id=link href='#'>link</a></section>
        <section id=stable><div style='padding:0.3rem'>wrapping result text with several words</div></section>");
    let [menu, link, css] = ["menu", "link", "css"].map(|id| by_id(&p, id));
    p.host.page.dom.set_text_content(menu, "updated");
    check(&mut p, &mut FixedTextMeasurer, true);
    p.host.page.dom.set_pseudo_state_direct(link, makepad_web_dom::PseudoState::HOVER, true);
    assert!(crate::hover_fast::try_fast_hover_update(&mut p.host, &[link]));
    p.host.page.dom.set_attr(menu, "style", "padding-top:7.3px");
    p.host.prepare_style_only();
    p.host.page.dom.set_text_content(menu, "second edit");
    check(&mut p, &mut FixedTextMeasurer, true);
    p.resize(280., 250., 1.);
    check(&mut p, &mut FixedTextMeasurer, false);
    let root = p.host.page.dom.document_element(p.host.page.doc).unwrap();
    p.host.page.dom.set_attr(root, "style", "font-size:21px");
    check(&mut p, &mut FixedTextMeasurer, false);
    p.host.page.dom.set_text_content(css, "main{display:grid} section{display:flow-root; padding:2px; font-family:Ahem}");
    check(&mut p, &mut FixedTextMeasurer, false);
    let stable = layout_id(by_id(&p, "stable"));
    let before = p.paint_tree().find(stable).unwrap().border_box.height;
    p.invalidate_fonts();
    check(&mut p, &mut makepad_web_paint::AhemTextMeasurer, false);
    assert_ne!(p.paint_tree().find(stable).unwrap().border_box.height, before);
}

#[test]
fn link_text_takes_the_link_colour_or_the_authors() {
    use makepad_web_types::Color;
    let link = "<a href='data:text/plain,hello'>save notes</a>";
    for (css, color) in [
        ("body{background:white}", Color::rgb(0, 0, 0xee)),
        (":root{color-scheme:dark}", Color::rgb(0x9e, 0x9e, 0xff)),
        ("a{color:#c81e00}", Color::rgb(0xc8, 0x1e, 0)),
        ("body{color:white} a{color:inherit}", Color::WHITE),
    ] {
        let mut p = page(&format!("<!doctype html><style>{css}</style><h1>Converted panels</h1>{link}"));
        p.host.flush_layout(&mut FixedTextMeasurer);
        let tree = p.paint_tree();
        let list = makepad_web_paint::build_display_list(tree, tree.viewport);
        let text: String = list.text_runs().filter(|run| run.color == color).map(|run| run.text.to_string()).collect();
        assert!(text.contains("save") && text.contains("notes"), "{css}: link text in {color:?} is {text:?}");
    }
}

#[test]
fn root_client_reads_coalesce_resize_and_pending_content_layout() {
    use crate::page::frame_view::tests::{load, run};
    let mut p = load("<!doctype html><style>body{margin:0} main{width:50vw}</style><main id=panel></main>");
    let before = p.host.page.full_layouts;
    let cascades = p.host.page.full_restyles;
    p.resize(420., 300., 1.);
    p.invalidate_render_tree();
    p.host.prepare_style_only();
    p.host.prepare_style_only();
    assert_eq!(p.host.page.full_restyles, cascades + 1);
    assert_eq!(p.host.page.full_layouts, before);
    assert_eq!(run(&mut p, "
        const root = document.documentElement;
        const w = root.clientWidth;
        panel.style.width = '60vw';
        [w,root.clientHeight,panel.offsetWidth].join(',')"), "420,300,252");
    assert_eq!(p.host.page.full_layouts, before + 1);
    assert_eq!(run(&mut p, "
        root.style.cssText = 'scrollbar-width:thin;overflow-y:scroll';
        [root.clientWidth,root.clientHeight].join(',')"), "414,300");
    assert_eq!(run(&mut p, "
        root.style.cssText = 'scrollbar-width:thin;overflow:auto;scrollbar-gutter:stable both-edges';
        const fixed = root.clientWidth;
        root.style.scrollbarGutter = 'auto';
        const short = root.clientWidth;
        panel.style.height = '500px';
        [fixed,short,root.clientWidth].join(',')"), "408,420,414");
}

#[test]
fn nested_containers_and_generated_content_keep_current_unit_bases_in_one_pass() {
    let mut p = page("<!doctype html><style>
        body{margin:0} main,section{container-type:inline-size}
        section::before{display:block;content:'';height:5px}
        @container (width < 300px){section::before{height:10cqw}}
        aside{display:flow-root}
        </style><aside id=stable>header</aside><main><section id=panel><b hidden></b></section></main>");
    let panel = by_id(&p, "panel");
    for (width, height, passes) in [(380., 5., 1), (250., 25., 2), (350., 5., 2), (390., 5., 1)] {
        p.resize(width, 300., 1.);
        // The first pass changes the viewport constraint. Only a
        // follow-up layout can reuse the header at the new width.
        check(&mut p, &mut FixedTextMeasurer, passes > 1);
        assert_eq!(p.last_layout_passes(), passes);
        assert_eq!(p.paint_tree().find(layout_id(panel)).unwrap().content_box.height, height);
        for map in [&p.host.styles.elements, &p.host.styles.before] {
            let style = map.get(&panel).unwrap();
            assert_eq!(style.inherited.ext.as_ref().unwrap().container_sizes.0, Some(width));
        }
    }
}

#[test]
fn a_container_breakpoint_reuses_unrelated_styles_and_fragments() {
    let mut p = page("<!doctype html><style>
        body{margin:0} section{display:flow-root} main{container-type:inline-size}
        b{display:block;height:10px}
        @container (width < 300px){main::before{content:'';display:block;height:5px} b{height:20px}}
        </style><section id=stable>header</section><main id=panel><div><b>label</b></div></main>");
    let stable = by_id(&p, "stable");
    let panel = layout_id(by_id(&p, "panel"));
    let saved = p.host.styles.elements.get_arc(&stable).unwrap().clone();
    for (width, height) in [(240., 25.), (400., 10.)] {
        p.resize(width, 300., 1.);
        check(&mut p, &mut FixedTextMeasurer, true);
        assert_eq!(p.last_layout_passes(), 2);
        assert_eq!(p.paint_tree().find(panel).unwrap().content_box.height, height);
        assert!(std::sync::Arc::ptr_eq(&saved, p.host.styles.elements.get_arc(&stable).unwrap()));
    }
}

#[test]
fn hiding_a_box_dirties_its_input_parent_and_keeps_unrelated_rows() {
    let mut p = page("<!doctype html><style>main{display:grid} section{display:flow-root}</style>
        <main><div id=title>first</div></main>
        <section><div id=slot style='display:contents'><div id=item>line</div></div></section>
        <section id=stable>another result</section>");
    let [title, item, slot] = ["title", "item", "slot"].map(|id| by_id(&p, id));
    for (node, display) in [(item, "none"), (item, "block"), (slot, "none"), (slot, "contents")] {
        p.host.page.dom.set_attr(node, "style", &format!("display:{display}"));
        p.host.page.dom.set_text_content(title, display);
        check(&mut p, &mut FixedTextMeasurer, true);
        assert_eq!(p.paint_tree().find(layout_id(item)).is_none(), display == "none");
    }
}

#[test]
fn button_labels_keep_text_boundaries_and_skip_hidden_subtrees() {
    use makepad_web_types::FormControlKind;
    let p = page("<!doctype html><button id=a> \tSend\n  now </button><button id=b>new<!-- -->s
        <b style='display:none'>hidden</b>item&nbsp;2</button><button id=c></button>
        <button id=d>new<span>s</span> item</button>");
    for (id, shown) in [("a", "Send now"), ("b", "news item\u{a0}2"), ("c", "")] {
        let b = p.paint_tree().find(layout_id(by_id(&p, id))).unwrap();
        let Some(FormControlKind::Button { label, .. }) = b.content.form() else { panic!("button {id}") };
        assert_eq!(label, shown);
    }
    let structured = p.paint_tree().find(layout_id(by_id(&p, "d"))).unwrap();
    assert!(structured.content.form().is_none());
    assert!(!structured.children.is_empty());
}

#[test]
fn a_clean_control_or_break_does_not_invalidate_its_formatting_context() {
    let mut p = page("<!doctype html><style>main{display:grid} section{display:flow-root}
        section::before{content:'Label'}</style><main><div id=other>one</div></main>
        <section id=stable>start<br><button id=action>Open</button></section>");
    let [other, action] = ["other", "action"].map(|id| by_id(&p, id));
    p.host.page.dom.set_text_content(other, "two");
    check(&mut p, &mut FixedTextMeasurer, true);
    p.host.page.dom.set_text_content(action, "Choose a longer name");
    p.host.page.dom.set_text_content(other, "three");
    check(&mut p, &mut FixedTextMeasurer, false);
    p.host.page.dom.set_text_content(other, "four");
    check(&mut p, &mut FixedTextMeasurer, true);
    p.host.page.dom.set_attr(action, "disabled", "");
    p.host.page.dom.set_text_content(other, "five");
    check(&mut p, &mut FixedTextMeasurer, false);
}

#[test]
fn a_video_changes_source_independently_of_its_dimensions() {
    use makepad_web_layout::PaintContent;
    use makepad_web_types::{ImageHandle, VideoHandle};
    let mut p = page("<!doctype html><style>main{display:grid}</style><main><div id=other>start</div></main>
        <section id=stable style='display:flow-root'><video id=v></video></section>");
    let [video, other] = ["v", "other"].map(|id| by_id(&p, id));
    let poster = ImageHandle(12);
    let pictures = &mut p.host.page.pictures;
    pictures.images.insert(video, pictures.states.len());
    pictures.states.push(ImageState::Raster { handle: poster, size: Size::new(80., 45.) });
    for (step, (frame, width, hit)) in [(None, 320., false), (None, 320., true), (Some(7), 320., false),
        (Some(7), 320., true), (Some(8), 320., false), (Some(8), 640., false), (None, 640., false)].into_iter().enumerate()
    {
        let size = Size::new(width, 180.);
        let handle = frame.map(VideoHandle);
        p.host.page.pictures.videos.insert(video, (handle, size));
        // The sibling edit lays the document out again, so an unchanged section is a direct hit.
        p.host.page.dom.set_text_content(other, &format!("step {step}"));
        check(&mut p, &mut FixedTextMeasurer, hit);
        let n = p.paint_tree().find(layout_id(video)).unwrap();
        assert_eq!(n.intrinsic_size(), Some(size), "{frame:?} {width}");
        assert_eq!(n.content, handle.map_or(PaintContent::Image(poster), PaintContent::Video), "{frame:?} {width}");
    }
}

#[test]
fn dropdown_reuses_siblings_after_bulk_insertion_and_removal() {
    let mut p = page("<style>main{display:grid} section{display:flow-root}</style>
        <main><div id=menu></div></main><section id=stable>result</section>");
    let menu = by_id(&p, "menu");
    let full = p.host.page.full_restyles;
    for _ in 0..400 {
        let dom = &mut p.host.page.dom;
        let row = dom.create_element(Namespace::Html, "div");
        dom.append_child(menu, row).unwrap();
        dom.set_text_content(row, "suggestion");
    }
    check(&mut p, &mut FixedTextMeasurer, true);
    assert_eq!(p.host.page.full_restyles, full);
    p.host.page.dom.set_text_content(menu, "short");
    check(&mut p, &mut FixedTextMeasurer, true);
    assert_eq!(p.host.page.full_restyles, full);
}

#[test]
fn paired_spa_partial_layout() {
    let timed = std::env::var_os("MAKEPAD_LAYOUT_BENCH").is_some();
    let (cards, rows, edits) = if timed { (50, 38, 12) } else { (3, 2, 2) };
    let card = format!("<section>{}</section>",
        "<div>Search result with a short summary and related links</div>".repeat(rows));
    let mut p = page(&format!("<!doctype html><style>main{{display:grid}} section{{display:flow-root}}</style>
        <main><div id=query>query</div><div>{}</div></main>{}",
        "<div>suggestion</div>".repeat(45), card.repeat(cards)));
    if timed { assert_eq!(p.paint_tree().nodes.len(), 2000); }
    let query = by_id(&p, "query");
    let mut text = TextMeasureCache::default();
    let mut reference = fresh(&mut p.host, &mut text, &mut FixedTextMeasurer);
    same_tree(p.paint_tree(), &reference);
    let (mut baseline, mut cached) = (Duration::ZERO, Duration::ZERO);
    let restyles = p.host.page.full_restyles;
    for i in 0..edits {
        p.host.page.dom.set_text_content(query, &format!("suggestion {i}"));
        p.host.prepare_style_only();
        for uncached in [i % 2 == 0, i % 2 != 0] {
            let start = Instant::now();
            if uncached {
                reference = fresh(&mut p.host, &mut text, &mut FixedTextMeasurer);
                baseline += start.elapsed();
            } else {
                assert!(p.host.flush_layout(&mut FixedTextMeasurer));
                cached += start.elapsed();
            }
        }
        let cache = &p.host.page.layout_reuse.as_ref().expect("full pass").cache;
        assert_eq!(cache.hits(), cards);
        same_tree(p.paint_tree(), &reference);
    }
    assert_eq!(p.host.page.full_restyles, restyles);
    if timed {
        eprintln!("boxes=2000 edits={edits} fresh_us={} cached_us={} speedup={:.3}x",
            baseline.as_micros(), cached.as_micros(), baseline.as_secs_f64() / cached.as_secs_f64());
    }
}
