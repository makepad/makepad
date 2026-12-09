//! Paint-only transition sampling against full restyles and layouts.
#![forbid(unsafe_code)]

use crate::hover_fast::tests::{by_id, center, hover, page, runs_of};
use super::{sample_animations_incremental, AnimSampleOutcome};
use crate::tree_build::layout_id;
use makepad_web_types::{Color, FixedTextMeasurer};
use std::time::Duration;

fn transform_page(parent: &str, child: &str, from: &str, to: &str) -> crate::PageSession {
    page(&format!("<!doctype html><style>
        @keyframes ghost {{ 0% {{transform:{from}}} 100% {{transform:{to}}} }}
        body {{margin:0}} #parent {{position:relative;width:100px;height:20px;{parent}}}
        #box {{width:100px;height:20px;background:red;transform:{from};
            animation:ghost 1s linear 60s forwards;{child}}}
        </style><div id=parent><div id=box></div></div>"))
}

// The delay keeps the initial layout at the authored "from" style, including transform:none.
fn sample_end(p: &mut crate::PageSession) -> AnimSampleOutcome {
    p.host.clock.advance(Duration::from_secs(61));
    let now = p.host.clock.anim_now();
    sample_animations_incremental(&mut p.host, now)
}

#[test]
fn transform_keyframe_inside_overflow_hidden_patches_paint_only() {
    use makepad_web_paint::{build_display_list, rasterize_display_list};
    use makepad_web_types::Point;

    let mut p = transform_page("overflow:hidden", "", "translateX(-100%)", "translateX(50%)");
    let id = layout_id(by_id(&p, "box"));
    let point = Point::new(75., 10.);
    assert_ne!(p.host.hit_test_fast(point).map(|h| h.node), Some(id));
    let before = p.paint_tree().find(id).unwrap().style.box_style.transform.clone();
    let layout_gen = p.host.paint_cache.layout_gen;
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    assert!(!p.host.dirty.layout_pending());
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen);
    assert_ne!(p.paint_tree().find(id).unwrap().style.box_style.transform, before);
    assert_eq!(p.host.hit_test_fast(point).map(|h| h.node), Some(id), "cached index finds the moved box");
    p.host.build_frame_display_list();
    let pixels = rasterize_display_list(p.display_list().unwrap(), &Default::default());
    assert_eq!(pixels.pixel(75, 10), Color::rgb(255, 0, 0));
    assert_ne!(pixels.pixel(105, 10), Color::rgb(255, 0, 0), "the parent clips the moved box");
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    let full = build_display_list(p.paint_tree(), p.host.viewport);
    let reference = rasterize_display_list(&full, &Default::default());
    assert!(pixels.rgba == reference.rgba, "incremental frame differs from full layout and paint");
}

#[test]
fn transform_inside_overflow_hidden_updates_parent_scroll_width_bit_exact() {
    for position in ["", "position:absolute;left:0;top:0"] {
        let mut p = transform_page("overflow:hidden", position, "translateX(0px)", "translateX(50px)");
        let parent = layout_id(by_id(&p, "parent"));
        assert_eq!(p.paint_tree().find(parent).unwrap().scroll_size().width, 100.);
        assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly, "{position}");
        assert!(!p.host.dirty.layout_pending());
        let patched = p.paint_tree().find(parent).unwrap();
        let (extent, size) = (patched.overflow_rect, patched.scroll_size());
        assert_eq!(size.width, 150., "{position}");
        p.host.dirty.layout = true;
        assert!(p.host.flush_layout(&mut FixedTextMeasurer));
        let full = p.paint_tree().find(parent).unwrap();
        assert_eq!((extent, size), (full.overflow_rect, full.scroll_size()), "{position}");
    }

    // Each successive leaf moves the union's left edge. Rebuilding its right edge from
    // x + width loses one ULP unless the emitter's in-flow maximum is retained.
    let mut p = page("<style>body{margin:0} #clip{position:relative;left:10.1px;width:100px;overflow:hidden}
        #clip>div{width:100px;height:1px;transform-origin:0 0}
        #first{transform:translateX(0px);animation:move 1s linear 60s forwards}
        @keyframes move{to{transform:translateX(.2px)}}</style>
        <div id=clip><div id=first></div><div style='transform:translateX(-10.65px)'></div>\
        <div style='transform:translateX(-20.3px)'></div></div>");
    let clip = layout_id(by_id(&p, "clip"));
    let rect_bits = |p: &crate::PageSession| {
        let r = p.paint_tree().find(clip).unwrap().overflow_rect;
        [r.x, r.y, r.width, r.height].map(f32::to_bits)
    };
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    let patched = rect_bits(&p);
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(patched, rect_bits(&p), "fractional in-flow overflow must match layout bit for bit");

    let mut p = transform_page("overflow:hidden", "margin-right:20px", "translateX(50px)",
        "matrix3d(1,0,0,0.001, 0,1,0,0, 0,0,1,0, 0,0,0,1)");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout, "incoming projective matrix");
    let parent = layout_id(by_id(&p, "parent"));
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(p.paint_tree().find(parent).unwrap().scroll_size().width, 120., "full layout includes flow margin");

    // The subtree restyle path has its own eligibility check before committing any changes.
    let mut p = page("<style>#clip{width:100px;overflow:hidden} #leaf{height:20px;transform:translateX(0px)}
        #leaf:hover{transform:translateX(50px)} #leaf:active{transform:matrix3d(1,0,0,.001,0,1,0,0,0,0,1,0,0,0,0,1)}
        </style><div id=clip><div id=leaf></div></div>");
    let (clip, leaf) = (layout_id(by_id(&p, "clip")), by_id(&p, "leaf"));
    p.host.page.dom.set_pseudo_state_direct(leaf, makepad_web_dom::PseudoState::HOVER, true);
    assert!(crate::hover_fast::apply_paint_only_restyle(&mut p.host, &[leaf]));
    assert_eq!(p.paint_tree().find(clip).unwrap().scroll_size().width, 150.);
    p.host.page.dom.set_pseudo_state_direct(leaf, makepad_web_dom::PseudoState::ACTIVE, true);
    assert!(!crate::hover_fast::apply_paint_only_restyle(&mut p.host, &[leaf]), "projective restyle needs layout");
}

#[test]
fn a_colour_animation_beside_a_lam_alef_of_two_owners_needs_layout() {
    let tinted = |body: &str| page(&format!("<!doctype html><style>
        @keyframes tint {{ 0% {{color:#000}} 100% {{color:#f00}} }}
        body {{margin:0}} #t {{animation:tint 1s linear 60s forwards}}
        </style><p dir=rtl>{body}</p>"));
    // The lam's colour decides whether layout draws it and the alef as one ligature.
    let mut p = tinted("<span id=t>\u{0644}</span>\u{0627}");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout, "the lam's box");
    // A Latin box a space sets apart keeps the paint-only path.
    let mut p = tinted("<span>\u{0644}</span>\u{0627} <span id=t>x</span>");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly, "a Latin box beside them");
}

/// Arabic for the discretionary-hyphen test: a lam directly before an alef (soft hyphens,
/// joiners and marks between) draws one 7px ligature and the alef nothing; alone a lam is 4 and
/// an alef 8; anything else 6. Per 10px of font size.
struct LamAlef;

impl makepad_web_types::TextMeasurer for LamAlef {
    fn font_metrics(&mut self, font: &makepad_web_types::FontSpec) -> makepad_web_types::FontMetrics {
        FixedTextMeasurer.font_metrics(font)
    }

    fn measure_width(&mut self, font: &makepad_web_types::FontSpec, text: &str) -> f32 {
        let quiet = |c: char| matches!(c, '\u{AD}' | '\u{200C}' | '\u{200D}' | '\u{064B}'..='\u{065F}');
        let letters: Vec<char> = text.chars().filter(|&c| !quiet(c)).collect();
        let width: f32 = letters.iter().enumerate().map(|(i, &c)| match c {
            '\u{0644}' if letters.get(i + 1) == Some(&'\u{0627}') => 7.0,
            '\u{0627}' if i > 0 && letters[i - 1] == '\u{0644}' => 0.0,
            '\u{0644}' => 4.0,
            '\u{0627}' => 8.0,
            _ => 6.0,
        }).sum();
        width * font.size_px / 10.0
    }
}

#[test]
fn recolouring_a_lam_before_a_discretionary_hyphen_lays_out_as_a_fresh_page_does() {
    use makepad_web_types::{PageCommand, WebInputEvent};
    let load = |css: &str| {
        let config = crate::RuntimeConfig { enable_js: false, ..crate::RuntimeConfig::default() };
        let mut p = crate::PageSession::new(makepad_web_types::Size::new(400., 300.), config);
        let html = format!("<!doctype html><style>body{{margin:0}} p{{font-size:10px;width:10px}} {css}</style>\
            <p id=p dir=rtl><span id=t>\u{644}&shy;</span>\u{627}</p>");
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut LamAlef);
        p.advance_time(Duration::ZERO, true, &mut LamAlef);
        p
    };
    let lines = |p: &crate::PageSession| {
        let tree = p.paint_tree();
        let b = tree.index_of(layout_id(by_id(p, "p"))).expect("the paragraph");
        tree.nodes[b].lines.iter().map(|l| l.items.iter().filter_map(|i| match i {
            makepad_web_layout::LineItem::Text(t) => Some((t.text.clone(), t.rect.x, t.rect.width)),
            _ => None,
        }).collect::<Vec<_>>()).collect::<Vec<_>>()
    };
    // Red, the lam (4) and the alef (8) do not fit 10px: the lam and a hyphen (6) end the first
    // line. Black, they draw one 7px ligature on one line.
    let fresh = lines(&load("#t{color:#000}"));
    assert_eq!((fresh.len(), fresh[0].iter().map(|r| r.2).sum::<f32>()), (1, 7.0), "black: one ligature: {fresh:?}");
    let red = load("#t{color:#f00} #t:hover{color:#000}");
    assert_eq!(lines(&red).len(), 2, "red: the lam and a hyphen, then the alef: {:?}", lines(&red));

    // A hover restyle: the pointer stays on the lam's side as it moves.
    let mut p = red;
    let b = p.paint_tree().find(layout_id(by_id(&p, "t"))).expect("the span").border_box;
    p.handle_command(PageCommand::Input(WebInputEvent::MouseMove { x: b.x + b.width - 1.0, y: b.y + b.height / 2.0 }), &mut LamAlef);
    p.advance_time(Duration::ZERO, true, &mut LamAlef);
    assert_eq!(lines(&p), fresh, "restyled black: as a fresh layout");

    // An animation to black.
    let mut p = load("@keyframes tint { 0% {color:#f00} 100% {color:#000} } #t{color:#f00;animation:tint 1s linear 60s forwards}");
    let layout_gen = p.host.paint_cache.layout_gen;
    p.advance_time(Duration::from_secs(61), true, &mut LamAlef);
    assert!(p.host.paint_cache.layout_gen > layout_gen, "the sample that rejoins the pair lays out");
    assert_eq!(lines(&p), fresh, "animated black: as a fresh layout");
}

#[test]
fn transform_none_to_translated_falls_back_to_layout() {
    let mut p = transform_page("overflow:hidden", "", "none", "translateX(10px)");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout);
}

#[test]
fn transform_inside_overflow_auto_scroll_container_falls_back_to_layout() {
    let mut p = transform_page("overflow:auto", "", "translateX(0px)", "translateX(50px)");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout);
}

#[test]
fn transform_without_clip_ancestor_falls_back_to_layout() {
    let mut p = transform_page("", "", "translateX(0px)", "translateX(50px)");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout);

    let mut p = page("<!doctype html><style>html{overflow:hidden;background:white} body{margin:0;
        width:100%;height:20px;transform:translateX(0px);animation:move 1s linear 60s forwards}
        @keyframes move{to{transform:translateX(50px)}}</style><body id=box></body>");
    let child = p.paint_tree().find(layout_id(by_id(&p, "box"))).unwrap();
    assert_eq!(child.parent, Some(0));
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout, "root content_size depends on its overflow");
}

#[test]
fn paint_only_color_transition_skips_full_restyle_and_layout() {
    let mut p = page("<style>a{color:#00f;transition:color 100ms linear} a:hover{color:#f00}</style>\
        <body style='margin:0'><a id=a href=#x>link</a><p id=p>other</p></body>");
    let (a, other) = (by_id(&p, "a"), by_id(&p, "p"));
    let layout_gen = p.host.paint_cache.layout_gen;
    let untouched = p.host.styles.elements[&other].inherited.clone();
    let color = |p: &crate::PageSession| {
        let runs = runs_of(p, a);
        assert!(!runs.is_empty() && runs.iter().all(|t| t.color == runs[0].color));
        runs[0].color
    };
    assert_eq!(color(&p), Color::rgb(0, 0, 255));
    let at = center(&p, a);
    hover(&mut p, at);
    assert!(p.host.animations.has_effects(), "the hover started a transition");
    assert_eq!(color(&p), Color::rgb(0, 0, 255), "it starts from the shown colour");
    p.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
    let mid = color(&p);
    assert!(mid.r > 100 && mid.r < 155 && mid.b > 100 && mid.b < 155 && mid.g == 0, "halfway: {mid:?}");
    assert!(p.host.base_styles.elements.len() <= 8, "sparse base styles: {}", p.host.base_styles.elements.len());
    p.advance_time(Duration::from_millis(60), true, &mut FixedTextMeasurer);
    assert_eq!(color(&p), Color::rgb(255, 0, 0), "it ends at the hover colour");
    assert!(!p.host.animations.has_effects() && p.host.base_styles.elements.is_empty() && p.host.animations.animated_nodes.is_empty());
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "no layout from the hover to the end");
    assert!(std::sync::Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &untouched), "no full restyle");
}

#[test]
fn geometry_transition_still_triggers_layout() {
    let mut p = page("<style>div{width:100px;height:20px;transition:width 100ms linear} div:hover{width:200px}</style>\
        <body style='margin:0'><div id=d>box</div></body>");
    let d = by_id(&p, "d");
    let width = |p: &crate::PageSession| p.paint_tree().find(layout_id(d)).expect("box").border_box.width;
    let layout_gen = p.host.paint_cache.layout_gen;
    let at = center(&p, d);
    hover(&mut p, at);
    p.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
    assert!((width(&p) - 150.).abs() < 0.5, "halfway: {}", width(&p));
    assert!(p.host.paint_cache.layout_gen > layout_gen, "a width transition lays out");
    p.advance_time(Duration::from_millis(60), true, &mut FixedTextMeasurer);
    assert_eq!(width(&p), 200.);
}

#[test]
fn finished_forwards_anim_on_svg_container_and_hidden_js_anim_settle_cleanly() {
    let html = r#"<!doctype html><style>
        @keyframes glow { from { opacity: 0.2; } to { opacity: 0.8; } }
        #wrap { animation: glow 50ms linear forwards; }
        #hidden { display: none; }
    </style><body style="margin:0"><div id=wrap><svg width="16" height="16"><path d="M0 0h16v16z"/></svg></div>
    <div id=hidden></div><script>
        document.getElementById('hidden').animate([{opacity: 0}, {opacity: 1}], {duration: 50});
    </script></body>"#;
    let mut p = crate::PageSession::new(makepad_web_types::Size::new(400., 300.), crate::RuntimeConfig::default());
    p.handle_command(makepad_web_types::PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    for _ in 0..8 {
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert!(!p.has_active_animations(), "display:none JS animation and finished CSS animation must settle");
    let layout_gen = p.host.paint_cache.layout_gen;
    for _ in 0..10 {
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "0 layouts after animations finish on SVG container");
}

#[test]
fn paint_only_filter_blur_and_gradient_js_animations_skip_full_layout() {
    let html = r#"<!doctype html><style>
        #blur { width: 80px; height: 40px; filter: blur(1px); }
        #grad { width: 80px; height: 40px; background-image: linear-gradient(90deg, red, blue); }
    </style><body style="margin:0"><div id=blur></div><div id=grad></div><script>
        document.getElementById('blur').animate([{filter: 'blur(1px)'}, {filter: 'blur(5px)'}], {duration: 100});
    </script></body>"#;
    let mut p = crate::PageSession::new(makepad_web_types::Size::new(400., 300.), crate::RuntimeConfig::default());
    p.handle_command(makepad_web_types::PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let layout_gen = p.host.paint_cache.layout_gen;
    p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(32), true, &mut FixedTextMeasurer);
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "non-stacking-flipping filter:blur animation patches paint-only");
}
