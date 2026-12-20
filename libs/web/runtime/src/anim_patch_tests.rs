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
    let before = p.paint_tree().find(id).unwrap().style.box_style.fx.transform.clone();
    let layout_gen = p.host.paint_cache.layout_gen;
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    assert!(!p.host.dirty.layout_pending());
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen);
    assert_ne!(p.paint_tree().find(id).unwrap().style.box_style.fx.transform, before);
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

/// Every box's overflow and the document's extent, bit for bit.
fn overflow_bits(p: &crate::PageSession) -> (Vec<[u32; 4]>, [u32; 2]) {
    let tree = p.paint_tree();
    let rects = tree.nodes.iter().map(|n| {
        let r = n.overflow_rect;
        [r.x, r.y, r.width, r.height].map(f32::to_bits)
    }).collect();
    (rects, [tree.content_size.width, tree.content_size.height].map(f32::to_bits))
}

/// Samples the animations' end in place, then checks every overflow against a full layout.
fn patched_overflow_matches_layout(p: &mut crate::PageSession, what: &str) {
    assert_eq!(sample_end(p), AnimSampleOutcome::PatchedPaintOnly, "{what}");
    assert!(!p.host.dirty.layout_pending(), "{what}");
    let patched = overflow_bits(p);
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(patched, overflow_bits(p), "{what}");
}

#[test]
fn a_transform_beyond_its_parent_refolds_each_ancestor_it_moves() {
    // An unclipped parent, and an unscrolled `overflow: auto` one.
    for parent in ["", "overflow:auto"] {
        let mut p = transform_page(parent, "", "translateX(0px)", "translateX(50px)");
        patched_overflow_matches_layout(&mut p, parent);
        let overflow = p.paint_tree().find(layout_id(by_id(&p, "parent"))).unwrap().overflow_rect;
        assert_eq!(overflow.right(), 150., "{parent}");
    }
    // A dot pulsing below each item of a padded list: the items and the list grow, up to a
    // box tall enough to hold them.
    let mut p = page("<!doctype html><style>body{margin:0} #wrap{height:120px}
        ul{margin:0;padding:3px 5px;list-style:none} li{position:relative;padding:2px 4px;height:16px}
        li>b{display:block;height:4px}
        li::before{content:'';position:absolute;left:10px;bottom:-4px;width:8px;height:8px;
            transform:scale(1);animation:pulse 1s linear 60s forwards}
        @keyframes pulse{to{transform:scale(4) translate(1.3px,2.7px)}}</style>
        <div id=wrap><ul id=list><li>a<b></b></li><li>b <i>c</i><b></b></li></ul></div>");
    let list = layout_id(by_id(&p, "list"));
    let before = p.paint_tree().find(list).unwrap().overflow_rect;
    patched_overflow_matches_layout(&mut p, "pulsing dots");
    assert_ne!(p.paint_tree().find(list).unwrap().overflow_rect, before, "the list's overflow moved");
}

#[test]
fn nested_rotations_refold_exact_shapes_in_place() {
    // Both layers of a spinner turn, with the innermost layer counter-rotating.
    // Rotating the bounds of its ink instead of the ink itself overstates the overflow.
    let mut p = page("<!doctype html><style>
        body{margin:0} #clip{overflow:hidden;width:40px;height:40px}
        #outer,#inner{width:40px;height:40px;transform:rotate(0deg);animation:turn 1s linear 60s forwards}
        #inner{animation-name:counter} #inner>div{width:60px;height:20px}
        @keyframes turn{to{transform:rotate(36deg)}} @keyframes counter{to{transform:rotate(-36deg)}}
        </style><div id=clip><div id=outer><div id=inner><div></div></div></div></div>");
    patched_overflow_matches_layout(&mut p, "nested rotations");
}

#[test]
fn nested_spinner_inside_a_scroller_does_not_reflow_its_siblings() {
    let mut p = page("<!doctype html><style>
        body{margin:0} #clip{position:relative;overflow:hidden;width:240px;height:120px}
        #sibling{width:100%;height:100%} #holder{position:absolute;left:100px;top:60px;width:40px;height:0}
        #outer,#inner{width:40px;height:40px;transform:rotate(0deg);animation:turn 1s linear 60s forwards}
        #outer{position:absolute;top:-20px} @keyframes turn{to{transform:rotate(27deg)}}
        </style><div id=clip><div id=sibling></div><div id=holder><div id=outer><div id=inner></div></div></div></div>");
    patched_overflow_matches_layout(&mut p, "positioned spinner beside in-flow content");
}

#[test]
fn nested_transforms_can_move_an_ancestors_overflow_with_equal_local_bounds() {
    let mut p = page("<!doctype html><style>
        body{margin:0} div{width:40px;height:20px} #clip{overflow:hidden}
        #outer,#inner{transform-origin:0 0;transform:matrix(1,0,1,1,0,0)}
        #inner{animation:lean 1s linear 60s forwards}
        @keyframes lean{to{transform:matrix(1,0,-1,1,20,0)}}
        </style><div id=clip><div id=outer><div id=inner></div></div></div>");
    let width = |p: &crate::PageSession, id: &str| p.paint_tree().find(layout_id(by_id(p, id))).unwrap().overflow_rect.width;
    assert_eq!((width(&p, "outer"), width(&p, "clip")), (60., 80.));
    patched_overflow_matches_layout(&mut p, "opposite shears");
    assert_eq!((width(&p, "outer"), width(&p, "clip")), (60., 60.));
}

#[test]
fn an_overflow_that_moves_under_a_scrolled_box_needs_layout() {
    use makepad_web_types::Point;
    // A 100px box whose absolute `::before` shrinks from twice its width back to its own,
    // inside a wider wrapper that keeps its overflow.
    let load = || page("<!doctype html><style>body{margin:0} #wrap{width:300px;height:40px}
        #owner{position:relative;width:100px;height:20px}
        #owner::before{content:'';position:absolute;left:0;top:0;width:100px;height:10px;transform-origin:0 0;
            transform:scaleX(2);animation:shrink 1s linear 60s forwards}
        @keyframes shrink{to{transform:scaleX(1)}}</style><div id=wrap><div id=owner></div></div>");
    patched_overflow_matches_layout(&mut load(), "unscrolled");
    // Scrolled into the range the shrink takes away: layout clamps the offset (and queues its
    // scroll events), so the patch leaves it to layout.
    let mut p = load();
    let owner = layout_id(by_id(&p, "owner"));
    assert_eq!(p.host.paint_tree.set_scroll_offset(owner, Point::new(80., 0.)), Some(Point::new(80., 0.)));
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout);
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(p.paint_tree().find(owner).unwrap().scroll_offset, Point::ZERO, "layout clamps the offset");
}

#[test]
fn an_overflow_that_first_gives_a_scroller_range_enables_its_scroll_button() {
    use makepad_web_css::PseudoElement;
    let mut p = page("<!doctype html><style>body{margin:0}
        #s{position:relative;overflow:auto;width:100px;height:40px}
        #s::before{content:'';position:absolute;left:0;top:0;width:100px;height:10px;transform-origin:0 0;
            transform:scaleX(1);animation:grow 1s linear 60s forwards}
        #s::scroll-button(inline-end){content:'>'}
        @keyframes grow{to{transform:scaleX(2)}}</style><div id=s></div>");
    let s = by_id(&p, "s");
    let disabled = |p: &crate::PageSession| p.host.input.carousel.disabled.get(&(s, PseudoElement::ScrollButtonInlineEnd)).copied();
    p.host.build_frame_display_list();
    assert_eq!(disabled(&p), Some(true), "no horizontal range yet");
    assert!(!p.host.input.carousel.needs_reconcile, "the frame reconciled the carousel");
    let layout_gen = p.host.paint_cache.layout_gen;
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "the range moved in place");
    p.host.build_frame_display_list();
    assert_eq!(disabled(&p), Some(false), "the new range enables the button");
}

#[test]
fn a_transform_moving_overflow_only_layout_holds_needs_layout() {
    let wrapped = |wrap: &str, margin: u32| page(&format!("<!doctype html><style>body{{margin:0}}
        #wrap{{width:200px;height:60px;{wrap}}} #parent{{position:relative;width:100px;height:20px;margin-bottom:{margin}px}}
        #box{{width:50px;height:20px;transform:rotate(0deg);animation:turn 1s linear 60s forwards}}
        @keyframes turn{{to{{transform:rotate(30deg) translateX(120px)}}}}</style>
        <div id=wrap><div id=parent><div id=box></div></div></div>"));
    for (wrap, why) in [
        ("", "the document's extent moves"),
        ("overflow:clip;overflow-clip-margin:30px", "a clip margin keeps part of the turned shape"),
        ("transform:rotate(10deg)", "a transform above maps the shape itself"),
    ] {
        assert_eq!(sample_end(&mut wrapped(wrap, 0)), AnimSampleOutcome::NeedsLayout, "{why}");
    }
    // The single child's flow fits until its margin extends past the scrollport.
    patched_overflow_matches_layout(&mut wrapped("overflow:hidden", 0), "zero-margin child");
    assert_eq!(sample_end(&mut wrapped("overflow:hidden", 80)), AnimSampleOutcome::NeedsLayout,
        "an untransformed child joins a scroll container's overflow with its margins");
    // A clip at the border box hands on that box alone, whatever turns inside it.
    patched_overflow_matches_layout(&mut wrapped("overflow:clip", 0), "overflow:clip");
}

#[test]
fn transform_of_the_root_child_falls_back_to_layout() {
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
fn idle_transitions_use_the_new_timing_without_recascading_the_page() {
    let mut p = page("<!doctype html><style>
        #panel{opacity:0} #panel.show{opacity:1;transition:opacity 200ms linear}
        #panel.hide{opacity:0;transition:opacity 100ms linear}
        @keyframes glow{from{opacity:0}to{opacity:1}} aside{animation:glow 2s linear paused}
        </style><div id=panel>panel</div><aside>unrelated</aside>");
    let id = by_id(&p, "panel");
    let initial = p.host.page.full_restyles;
    let opacity = |p: &crate::PageSession| p.host.styles.elements[&id].box_style.fx.opacity;
    for (class, half, from, to) in [("show", 100, 0., 1.), ("hide", 50, 1., 0.)] {
        p.host.page.dom.set_attr(id, "class", class);
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(opacity(&p), from);
        p.advance_time(Duration::from_millis(half), true, &mut FixedTextMeasurer);
        assert!((opacity(&p) - 0.5).abs() < 0.001);
        p.advance_time(Duration::from_millis(half + 1), true, &mut FixedTextMeasurer);
        assert_eq!(opacity(&p), to);
    }
    p.host.page.dom.remove_attr(id, "class");
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(p.host.page.full_restyles, initial);
    assert!(p.host.animations.transitions.is_empty());
    assert_eq!(p.host.animations.animations.len(), 1);
}

#[test]
fn transition_all_and_named_overrides_start_each_property_once() {
    use crate::page::frame_view::tests::{load, run};
    for rules in ["all 1s, outline-offset 2s", "outline-offset 1s, outline-offset 2s"] {
        let mut p = load(&format!("<!doctype html><style>
            #box {{outline:solid 1px;outline-offset:0px}}
            #box.on {{outline-offset:10px;transition:{rules}}}
            </style><div id=box></div>"));
        assert_eq!(run(&mut p, "box.className='on'; box.getAnimations().map(a=>a.transitionProperty+':'+a.effect.getTiming().duration).join()"),
            "outline-offset:2000", "{rules}");
    }
}

#[test]
fn replacing_a_css_animation_does_not_restart_unrelated_boxes() {
    use crate::page::frame_view::tests::{assert_renders_as, load, run};
    let html = r#"<!doctype html><style>
        @keyframes fade { from {opacity:.25} to {opacity:.75} }
        section {width:140px;height:60px;overflow:hidden}
        i {display:block;width:40px;height:20px;background:red;animation:fade 5s linear infinite paused}
        </style><section id=box><i id=old></i></section><div id=other><b id=row>moved</b></div>"#;
    for (insert, expected) in [("row", "0"), ("old", "1")] {
        let mut p = load(html);
        let mut full = load(html);
        for tab in [&mut p, &mut full] {
            run(tab, "var was=old.getAnimations()[0], item=old, events=[]; item.addEventListener('animationcancel',e=>events.push(e.animationName)); 0");
            tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        }
        let before = p.host.page.full_restyles;
        full.host.dirty.style = true;
        for tab in [&mut p, &mut full] {
            run(tab, &format!("box.replaceChildren({insert}); box.offsetHeight"));
            tab.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
            assert_eq!(run(tab, "item.getAnimations().length"), expected);
            assert_eq!(run(tab, "was.playState"), "idle");
            assert_eq!(run(tab, "events.join()"), "fade");
        }
        if insert == "row" { assert_eq!(p.host.page.full_restyles, before); }
        assert_renders_as(&p, &full, false, insert);
    }
}

#[test]
fn removing_a_transition_in_flight_cancels_the_sample() {
    let mut p = page("<!doctype html><style>
        .shown{transition:opacity 200ms linear;opacity:0} .removed{opacity:.875}
        </style><div id=panel>panel</div>");
    let id = by_id(&p, "panel");
    p.host.page.dom.set_attr(id, "class", "shown");
    p.host.flush_layout(&mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
    assert!((p.host.styles.elements[&id].box_style.fx.opacity - 0.75).abs() < 0.001);
    p.host.page.dom.set_attr(id, "class", "removed");
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert!(p.host.animations.transitions.is_empty());
    assert_eq!(p.host.styles.elements[&id].box_style.fx.opacity, 0.875);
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

/// Samples the end of the page's animations, then checks the patched frame against a full
/// layout and paint of the same styles, pixel for pixel.
fn assert_patched_as_layout_paints(p: &mut crate::PageSession, what: &str) {
    use makepad_web_paint::{build_display_list, rasterize_display_list};
    let layout_gen = p.host.paint_cache.layout_gen;
    assert_eq!(sample_end(p), AnimSampleOutcome::PatchedPaintOnly, "{what}");
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "{what}: no layout");
    p.host.build_frame_display_list();
    let pixels = rasterize_display_list(p.display_list().unwrap(), &Default::default());
    let content = p.paint_tree().content_size;
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(p.paint_tree().content_size, content, "{what}: content size");
    let reference = rasterize_display_list(&build_display_list(p.paint_tree(), p.host.viewport), &Default::default());
    assert!(pixels.rgba == reference.rgba, "{what}: the patched frame differs from a full layout and paint");
}

#[test]
fn transforms_inside_the_parent_box_patch_paint_only_as_layout_paints_them() {
    for (from, to) in [
        ("transform:translate(0px,0px)", "transform:translate(10px,5px) rotate(10deg)"),
        ("translate:0px", "translate:10px 5px"),
        ("rotate:0deg", "rotate:10deg"),
        ("scale:1", "scale:1.2"),
    ] {
        let mut p = page(&format!("<!doctype html><style>@keyframes move {{ 0% {{{from}}} 100% {{{to}}} }}
            body {{margin:0}} #parent {{display:flow-root;width:200px;height:100px}}
            #box {{margin:20px;width:50px;height:20px;background:#f00;{from};animation:move 1s linear 60s forwards}}
            #box>div {{width:10px;height:10px;background:#00f}}
            </style><div id=parent><div id=box><div></div></div></div>"));
        assert_patched_as_layout_paints(&mut p, to);
    }
}

#[test]
fn a_transform_that_comes_beside_a_transformed_sibling_patches_when_stacking_stays() {
    let flip = |stacking: &str| page(&format!("<!doctype html><style>@keyframes grow {{ to {{transform:scale(1.1)}} }}
        body {{margin:0}} #parent {{display:flow-root;width:200px;height:100px}}
        #other {{width:20px;height:20px;background:#00f;transform:translateX(5px)}}
        #box {{margin:20px;width:50px;height:20px;background:#f00;{stacking};animation:grow 1s linear 60s forwards}}
        </style><div id=parent><div id=other></div><div id=box></div></div>"));
    assert_patched_as_layout_paints(&mut flip("position:relative;z-index:0"), "a stacking box gains a transform");
    assert_eq!(sample_end(&mut flip("")), AnimSampleOutcome::NeedsLayout, "the transform makes a stacking context");
}

#[test]
fn pseudo_element_animations_patch_their_own_boxes() {
    let mut p = page("<!doctype html><style>
        @keyframes tint { to {background-color:#f00} } @keyframes fade { to {opacity:.8} }
        body {margin:0} #t {width:100px;height:20px}
        #t::before {content:'';display:inline-block;width:20px;height:10px;background:#000;animation:tint 1s linear 60s forwards}
        #t::after {content:'';display:inline-block;width:20px;height:10px;background:#00f;opacity:.2;animation:fade 1s linear 60s forwards}
        </style><div id=t></div>");
    assert_patched_as_layout_paints(&mut p, "::before and ::after");
}

#[test]
fn only_changes_an_inline_svg_shows_need_layout() {
    let wrapped = |anim: &str| page(&format!("<!doctype html><style>@keyframes a {{ to {{{anim}}} }}
        body {{margin:0}} #wrap {{opacity:.2;color:#000;animation:a 1s linear 60s forwards}}
        </style><div id=wrap><svg width=16 height=16><path fill=currentColor d='M0 0h16v16z'/></svg></div>"));
    assert_patched_as_layout_paints(&mut wrapped("opacity:.8"), "opacity above an inline svg");
    assert_eq!(sample_end(&mut wrapped("color:#f00")), AnimSampleOutcome::NeedsLayout, "its currentColor");
    let mut p = page("<!doctype html><style>@keyframes a { to {opacity:.8} } body {margin:0}
        #r {opacity:.2;animation:a 1s linear 60s forwards}</style>
        <svg width=16 height=16><rect id=r width=16 height=16 /></svg>");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout, "a shape inside the svg");
}

#[test]
fn fading_canvas_reuses_the_list_but_emits_each_opacity_update() {
    use makepad_web_types::{PageCommand, Size};
    // Load and all twelve samples share one manual clock. A cold load
    // must not run down the two-second animation before the first tick.
    let config = crate::RuntimeConfig { enable_js: false, deterministic_clock: true, ..Default::default() };
    let mut p = crate::PageSession::new(Size::new(400., 300.), config);
    let html = format!("<!doctype html><style>
        @keyframes fade {{ to {{opacity:.9}} }}
        body {{ margin:0 }} canvas {{ position:absolute;opacity:.1;background:red;animation:fade 2s linear 60s forwards }}
        </style><div style='opacity:.8;height:40px'><canvas width=80 height=40></canvas></div>{}",
        "<div style='height:2px;background:blue'></div>".repeat(100));
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    let start = p.render_work().display_lists_rebuilt;
    let mut gen = p.frame_structure_gen();
    assert_eq!(p.host.clock.anim_now(), 0.);
    p.host.clock.advance(Duration::from_secs(60));
    for frame in 1..=12 {
        let events = p.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
        assert!(events.iter().any(|e| matches!(e, crate::RuntimeEvent::Page(makepad_web_types::PageEvent::Frame(_)))),
            "frame {frame}, clock {} ms", p.host.clock.anim_now());
        assert_ne!(p.frame_structure_gen(), gen, "a simultaneous scroll cannot reuse the old frame");
        gen = p.frame_structure_gen();
    }
    let full = makepad_web_paint::build_display_list(p.paint_tree(), p.host.viewport);
    let pixels = |list| makepad_web_paint::rasterize_display_list(list, &Default::default()).rgba;
    assert!(pixels(&full) == pixels(p.display_list().unwrap()));
    assert_eq!(p.render_work().display_lists_rebuilt - start, 0, "opacity updates rebuilt the page");
}

#[test]
fn fading_scopes_survive_scroll_and_discard_pending_values_on_rebuild() {
    use crate::scroll_fast::FrameChange;
    let load = || page("<!doctype html><style>
        @keyframes fade { to {opacity:.85} } body{margin:0;height:2000px}
        #a,#b{height:40px;opacity:.2;animation:fade 1s linear 60s forwards}
        #a{background:red} #b{background:blue}
        </style><div style='opacity:.1'></div><div id=a></div><div id=b></div>");
    for invalidate in [false, true] {
        let mut p = load();
        let before = p.display_list().unwrap().clone();
        assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
        assert_eq!(p.display_list(), Some(&before), "the previous list stays intact until commit");
        if invalidate {
            p.host.paint_cache.invalidate_paint();
            assert_eq!(p.host.build_frame_display_list(), FrameChange::Rebuilt);
            assert!(!p.host.paint_cache.rebuilt_matches_previous());
        } else {
            p.host.paint_tree.viewport_scroll = makepad_web_types::Point::new(0., 12.);
            let FrameChange::Patched { opacity, scrolled: true } = p.host.build_frame_display_list()
                else { panic!("both fades and the scroll must commit together") };
            assert_eq!(opacity.len(), 2);
        }
        assert_eq!(p.host.build_frame_display_list(), FrameChange::Same);
        let full = makepad_web_paint::build_display_list(p.paint_tree(), p.host.viewport);
        let pixels = |list| makepad_web_paint::rasterize_display_list(list, &Default::default()).rgba;
        assert!(pixels(&full) == pixels(p.display_list().unwrap()));
    }
}

#[test]
fn animations_that_paint_nothing_in_the_window_keep_the_frame_list() {
    use crate::scroll_fast::FrameChange;
    let load = |spin_top: u32| page(&format!("<!doctype html><style>
        @keyframes spin {{ to {{transform:rotate(360deg)}} }} @keyframes tint {{ to {{background-color:#0f0}} }}
        body {{margin:0}} #holder {{position:absolute;top:{spin_top}px;left:0;width:200px;height:100px}}
        #spin {{position:absolute;left:30px;top:30px;width:40px;height:40px;background:#f00;
            transform:rotate(0deg);animation:spin 8s linear 60s infinite}}
        #fade {{width:40px;height:40px;background:#00f;opacity:0;animation:tint 8s linear 60s infinite}}
        #hid {{visibility:hidden;width:40px;height:40px;background:#00f;animation:tint 8s linear 60s infinite}}
        </style><div id=fade></div><div id=hid></div><div style='height:3000px'></div>
        <div id=holder><div id=spin></div></div>"));
    let mut p = load(2000);
    p.host.build_frame_display_list();
    let gen = p.host.paint_cache.structure_gen;
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    assert_eq!(p.host.build_frame_display_list(), FrameChange::Same, "offscreen, transparent and hidden boxes keep the list");
    assert_eq!(p.host.paint_cache.structure_gen, gen);
    // Scrolled to it, the box shows where a full layout puts it.
    p.host.paint_tree.viewport_scroll = makepad_web_types::Point::new(0., 1900.);
    assert_eq!(p.host.build_frame_display_list(), FrameChange::Rebuilt);
    let pixels = makepad_web_paint::rasterize_display_list(p.display_list().unwrap(), &Default::default());
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    assert_eq!(p.paint_tree().viewport_scroll.y, 1900.);
    let full = makepad_web_paint::build_display_list(p.paint_tree(), p.host.viewport);
    assert!(pixels.rgba == makepad_web_paint::rasterize_display_list(&full, &Default::default()).rgba);

    let mut p = load(100);
    p.host.build_frame_display_list();
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    assert_eq!(p.host.build_frame_display_list(), FrameChange::Rebuilt, "a box in the window rebuilds the list");
}

#[test]
fn only_ticks_that_move_a_box_move_the_scroll_regions() {
    for (anim, moves) in [("tint", false), ("slide", true)] {
        let mut p = page(&format!("<!doctype html><style>
            @keyframes tint {{ to {{background-color:#0f0}} }} @keyframes slide {{ to {{transform:translateX(20px)}} }}
            body {{margin:0}} .a {{width:40px;height:40px;background:#00f;transform:translateX(0);
                animation:{anim} 8s linear 60s infinite}}
            </style><div class=a></div><div class=a style='margin-top:3000px'></div>"));
        p.host.build_frame_display_list();
        let gen = p.host.paint_cache.geometry_gen;
        assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly, "{anim}");
        assert_eq!(p.host.paint_cache.geometry_gen != gen, moves, "{anim}: seen and unseen boxes");
    }
}

#[test]
fn a_wrapping_pseudo_element_patches_every_fragment() {
    let mut p = page("<!doctype html><style>@keyframes tint { from {background:#f00} to {background:#00f} }
        body{margin:0} p{margin:0;width:60px;font-size:10px}
        p::before{content:'aaa bbb ccc ddd';padding:0 3px;background:#f00;animation:tint 1s linear 60s forwards}
        </style><p id=p></p>");
    let owner = crate::tree_build::layout_id(by_id(&p, "p"));
    let lines = p.paint_tree().find(owner).unwrap().lines.len();
    assert!(lines > 1, "the pseudo-element wraps over {lines} lines");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    p.host.build_frame_display_list();
    let pixels = makepad_web_paint::rasterize_display_list(p.display_list().unwrap(), &Default::default());
    p.host.dirty.layout = true;
    assert!(p.host.flush_layout(&mut FixedTextMeasurer));
    let full = makepad_web_paint::build_display_list(p.paint_tree(), p.host.viewport);
    assert!(pixels.rgba == makepad_web_paint::rasterize_display_list(&full, &Default::default()).rgba,
        "every line's fragment shows the new background");
}

#[test]
fn an_animation_under_display_none_needs_no_layout() {
    let html = "<!doctype html><style>@keyframes tint { to {color:#00f} }
        a,a::before{animation:tint 1s linear 60s forwards} a::before{content:'x'}</style>";
    for (body, outcome) in [
        ("<div style='display:none'><p><a>a</a></p></div><p>b</p>", AnimSampleOutcome::Unchanged),
        ("<p style='display:none'><a>a</a></p><p><a>b</a></p>", AnimSampleOutcome::PatchedPaintOnly),
    ] {
        let mut p = page(&format!("{html}{body}"));
        assert_eq!(sample_end(&mut p), outcome, "{body}");
    }
}

#[test]
fn hidden_boxes_that_still_paint_rebuild_the_frame_list() {
    use crate::scroll_fast::FrameChange;
    for body in [
        // The visible span paints in the hidden span's inline group.
        "<p><span id=t style='visibility:hidden'>a <span style='visibility:visible'>b</span></span></p>",
        // An SVG filter floods even a hidden box's empty source.
        "<svg width=0 height=0><filter id=f><feFlood flood-color='#0f0'/></filter></svg>\
         <div id=t style='visibility:hidden;width:40px;height:40px;filter:url(#f)'></div>",
    ] {
        let mut p = page(&format!("<!doctype html><style>@keyframes fade {{ from {{opacity:.2}} to {{opacity:.8}} }}
            body {{margin:0}} #t {{opacity:.2;animation:fade 1s linear 60s forwards}}</style>{body}"));
        p.host.build_frame_display_list();
        assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly, "{body}");
        assert_eq!(p.host.build_frame_display_list(), FrameChange::Rebuilt, "{body}");
    }
}

#[test]
fn a_transform_over_a_slotted_fixed_box_needs_layout() {
    // The wrapper's transform would hold the fixed box that its slot shows.
    let mut p = page("<!doctype html><style>body{margin:0} #host{position:relative;width:200px;height:100px}</style>
        <div id=host><template shadowrootmode=open><style>
            @keyframes on { to {transform:translateX(0px)} }
            div{width:100px;height:20px} #sib{transform:translateX(1px)}
            #w{position:relative;z-index:0;animation:on 1s linear 60s forwards}
        </style><div id=sib></div><div id=w><slot></slot></div></template>
        <div style='position:fixed;left:0;top:0;width:10px;height:10px'></div></div>");
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::NeedsLayout);
}

#[test]
fn opacity_transition_restacks_without_laying_out_the_page() {
    use makepad_web_paint::{build_display_list, rasterize_display_list};
    use makepad_web_types::Point;

    let html = format!("<!doctype html><style>
        body {{margin:0}} #rail {{width:160px;height:40px}}
        #fade {{width:100px;height:20px;transition:opacity 100ms linear;background:red}}
        #cover {{width:80px;height:20px;margin-top:-10px;background:blue}}
        #rail.on #fade {{opacity:.4}}
        </style><div id=rail><div id=fade></div><div id=cover></div></div>{}",
        "<div style='height:2px'></div>".repeat(150));
    let (mut p, mut full) = (page(&html), page(&html));
    let rail = by_id(&p, "rail");
    let (fade, cover) = (layout_id(by_id(&p, "fade")), layout_id(by_id(&p, "cover")));
    let at = Point::new(30., 15.);
    let start = p.render_work().boxes_laid_out;
    assert_eq!(p.host.hit_test_fast(at).unwrap().node, cover);
    for (class, from, to) in [("on", 1., 0.4f32), ("", 0.4, 1.)] {
        p.host.page.dom.set_attr(rail, "class", class);
        full.host.page.dom.set_attr(rail, "class", class);
        full.host.dirty.style = true;
        for (dt, expected) in [(0, from), (50, 0.7), (60, to)] {
            full.host.dirty.layout = true;
            for tab in [&mut p, &mut full] {
                tab.advance_time(Duration::from_millis(dt), true, &mut FixedTextMeasurer);
            }
            let actual = p.paint_tree().find(fade).unwrap();
            assert!((actual.style.box_style.fx.opacity - expected).abs() < 0.0001, "{class} +{dt} ms");
            assert_eq!(actual.border_box, full.paint_tree().find(fade).unwrap().border_box);
            assert_eq!(p.host.hit_test_fast(at).unwrap().node, if expected < 1. { fade } else { cover });
            let pixels = rasterize_display_list(p.display_list().unwrap(), &Default::default());
            let reference = build_display_list(full.paint_tree(), full.host.viewport);
            assert!(pixels.rgba == rasterize_display_list(&reference, &Default::default()).rgba, "{class} +{dt} ms");
        }
    }
    assert_eq!(p.render_work().boxes_laid_out - start, 0, "an opacity transition reran layout");
}

#[test]
fn opacity_restack_checks_positioned_descendants_and_geometry() {
    let load = |other: &str, extra: &str| page(&format!("<!doctype html><style>
        @keyframes fade {{to {{opacity:.5;{extra}}}}}
        #box {{height:30px;animation:fade 1s linear 60s forwards}}
        #child {{height:10px;width:10px;background:red}} {other}
        </style><div id=box><div id=child></div></div>"));
    assert_eq!(sample_end(&mut load("", "")), AnimSampleOutcome::PatchedPaintOnly);
    for display in ["flex", "grid", "flow-root"] {
        let css = format!("#box{{display:{display}}}");
        assert_eq!(sample_end(&mut load(&css, "")), AnimSampleOutcome::PatchedPaintOnly, "{display}");
        let positioned = format!("{css} #child{{position:absolute}}");
        assert_eq!(sample_end(&mut load(&positioned, "")), AnimSampleOutcome::NeedsLayout, "{display}");
    }
    for css in ["#child{position:absolute}", "#child{position:fixed}", "#box::before{content:'';position:absolute}"] {
        assert_eq!(sample_end(&mut load(css, "")), AnimSampleOutcome::NeedsLayout, "{css}");
    }
    assert_eq!(sample_end(&mut load("", "margin-bottom:20px")), AnimSampleOutcome::NeedsLayout);
}

#[test]
fn absolute_layer_gaining_an_animated_transform_respects_the_containing_block() {
    let load = |child: &str| page(&format!("<!doctype html><style>
        @keyframes slide {{to {{transform:translateX(60px)}}}}
        body {{margin:0}} #rail {{position:relative;width:140px;height:20px}}
        #base, #layer {{position:absolute;left:0;top:0;width:30px;height:10px}}
        #base {{background:blue;transform:scaleX(1.2)}} #layer {{background:red;animation:slide 1s linear 60s forwards}}
        </style><div id=rail><div id=base></div><div id=layer>{child}</div></div>"));
    let mut p = load("");
    let layer = layout_id(by_id(&p, "layer"));
    let at = makepad_web_types::Point::new(72., 5.);
    assert_ne!(p.host.hit_test_fast(at).map(|h| h.node), Some(layer));
    assert_eq!(sample_end(&mut p), AnimSampleOutcome::PatchedPaintOnly);
    assert_eq!(p.host.hit_test_fast(at).map(|h| h.node), Some(layer));
    let mut fixed = load("<span style='position:fixed;left:0;top:0;width:8px;height:8px'></span>");
    assert_eq!(sample_end(&mut fixed), AnimSampleOutcome::NeedsLayout);
}

#[test]
fn w2c_default_window_publishes_css_and_script_tracks() {
    use makepad_web_types::display_list::{CompositorValue, TimelineBinding};
    let mut p = crate::PageSession::new(makepad_web_types::Size::new(400., 300.), crate::RuntimeConfig::default());
    let html = r#"<!doctype html><style>
        @keyframes slide { from { transform:translateX(0px) } to { transform:translateX(120px) } }
        body { margin:0; height:4000px }
        #box { width:80px; height:30px; background:red; animation:slide 10s linear infinite; animation-timeline:scroll(root) }
        </style><div id=box></div><script>
        document.getElementById('box').animate([{opacity:1},{opacity:0.2}],{duration:5000,iterations:Infinity})
        </script>"#;
    p.handle_command(makepad_web_types::PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    p.host.build_frame_display_list();
    let list = p.display_list().unwrap();
    let tracks = &list.compositor_anims;
    assert!(list.layer_slots.len() >= 2, "{:?}", list.layer_slots);
    assert!(tracks.iter().any(|t| matches!(t.timeline, TimelineBinding::ScrollTimeline { .. })
        && matches!(t.keyframes[1].value, CompositorValue::Transform(m) if m[4] == 120.)), "{tracks:?}");
    assert!(tracks.iter().any(|t| matches!(t.timeline, TimelineBinding::DocumentTime)
        && matches!(t.keyframes[1].value, CompositorValue::Opacity(a) if a == 0.2)), "{tracks:?}");

    let before = p.render_work();
    let gen = p.frame_structure_gen();
    assert!(p.has_active_animations() && p.has_pending_raf(), "a standalone page still owns its samples");
    p.site_frame_gen = Some(gen);
    assert!(p.has_active_animations() && !p.has_pending_raf());
    assert_eq!(p.next_wakeup(), None, "scroll and infinite WAAPI tracks need no site timer");
    for _ in 0..12 {
        let events = p.advance_time(Duration::from_nanos(8_333_333), true, &mut FixedTextMeasurer);
        assert!(!events.iter().any(|e| matches!(e, crate::RuntimeEvent::Page(makepad_web_types::PageEvent::Frame(_)))));
    }
    assert_eq!(p.frame_structure_gen(), gen);
    assert_eq!(p.render_work().display_lists_rebuilt, before.display_lists_rebuilt);
    assert_eq!(p.render_work().boxes_laid_out, before.boxes_laid_out);
    p.site_frame_gen = Some(gen.wrapping_add(1));
    assert!(p.has_pending_raf(), "a stale commit cannot take the next sample");
    p.site_frame_gen = Some(gen);
    let eval = |source: &str| makepad_web_types::PageCommand::EvalJs { id: 1, source: source.into() };
    p.handle_command(eval("var io = new IntersectionObserver(() => {}); io.observe(document.getElementById('box'))"), &mut FixedTextMeasurer);
    assert!(p.has_pending_raf(), "live geometry observations still need samples");
    p.handle_command(eval("io.disconnect()"), &mut FixedTextMeasurer);
    assert!(!p.has_pending_raf(), "a disconnected observer has no work");
    p.handle_command(eval("requestAnimationFrame(() => {})"), &mut FixedTextMeasurer);
    assert!(p.has_pending_raf(), "a script callback still needs a turn");
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    assert!(!p.has_pending_raf());
}

#[test]
fn w2int_partial_animation_promotion_keeps_site_frames() {
    let mut p = page(r#"<!doctype html><style>
        @keyframes mixed { from { opacity:.2; width:40px } to { opacity:.8; width:80px } }
        div { height:40px; background:red; animation:mixed 10s linear infinite }
        </style><div></div>"#);
    assert_eq!(p.display_list().unwrap().compositor_anims.len(), 1);
    p.site_frame_gen = Some(p.frame_structure_gen());
    assert!(p.has_pending_raf(), "the site still owns width");
}

fn stepped_fade(script: &str) -> crate::PageSession {
    use crate::page::frame_view::tests::{load, run};
    let mut p = load(r#"<!doctype html><style>body{margin:0;height:2000px}
        #box{width:50px;height:40px;background:red}</style><div id=box></div>"#);
    for ms in [0, 15] {
        p.advance_time(Duration::from_millis(ms), true, &mut FixedTextMeasurer);
    }
    run(&mut p, &format!("var el = document.getElementById('box'); {script}"));
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
    p.site_frame_gen = Some(p.frame_structure_gen());
    p
}

#[test]
fn stepped_opacity_keeps_paint_on_site_and_delivers_intersections_and_finish() {
    use crate::page::frame_view::tests::run;
    let mut p = stepped_fade(r#"
        var records = [], done = 0, io = new IntersectionObserver(es => records.push(es[0].isIntersecting));
        io.observe(el);
        var fade = el.animate([{opacity:0},{opacity:1}], {duration:5000, easing:'steps(75)'});
        fade.finished.then(() => done++);"#);
    assert!(p.display_list().unwrap().compositor_anims.is_empty());
    assert!(!p.has_pending_raf());
    assert_eq!(run(&mut p, "records.join(',')"), "true");
    let node = by_id(&p, "box");
    let sample = p.host.styles.elements.get_arc(&node).unwrap().clone();
    let gen = p.frame_structure_gen();
    p.advance_time(Duration::from_millis(50), false, &mut FixedTextMeasurer);
    assert_eq!(p.host.animations.last_sampled_ms, Some(p.host.clock.anim_now()));
    assert!(std::sync::Arc::ptr_eq(&sample, p.host.styles.elements.get_arc(&node).unwrap()),
        "an intervening timer retains the sampled style");
    assert_eq!(p.frame_structure_gen(), gen);
    let due = p.next_wakeup().unwrap();
    assert!((16.6..16.7).contains(&(due.as_secs_f64() * 1000.)));
    p.advance_time(due, false, &mut FixedTextMeasurer);
    assert_ne!(p.frame_structure_gen(), gen, "site published the first jump");
    assert_eq!(p.paint_tree().find(layout_id(node)).unwrap().style.box_style.fx.opacity, 1. / 75.);
    assert!(p.has_pending_raf(), "wait for publication of the new generation");
    p.site_frame_gen = Some(p.frame_structure_gen());
    p.host.intersection_pending = true;
    assert!(p.has_pending_raf());
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    assert!(!p.has_pending_raf());
    p.host.paint_cache.moved_geometry();
    assert!(p.has_pending_raf(), "unobserved geometry still needs a turn");
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    // The third step rounds down in f32. Its deadline must still advance.
    for i in 2..=4 {
        let due = p.next_wakeup().unwrap();
        assert!((66.6..66.7).contains(&(due.as_secs_f64() * 1000.)));
        p.advance_time(due, false, &mut FixedTextMeasurer);
        assert_eq!(p.paint_tree().find(layout_id(node)).unwrap().style.box_style.fx.opacity, i as f32 / 75.);
        p.site_frame_gen = Some(p.frame_structure_gen());
    }
    p.scroll_viewport_to(0., 700., &mut FixedTextMeasurer);
    assert_eq!(run(&mut p, "records.join(',')"), "true,false");
    p.site_frame_gen = Some(p.frame_structure_gen());
    p.advance_time(Duration::from_secs(5), false, &mut FixedTextMeasurer);
    assert_eq!(run(&mut p, "done + ':' + fade.playState"), "1:finished");
}

#[test]
fn animation_seeks_reuse_geometry_until_the_sample_moves_a_box() {
    use crate::page::frame_view::tests::run;
    let mut p = stepped_fade("
        var fade = el.animate([{opacity:0},{opacity:1}], {duration:1000, fill:'both'});
        fade.pause(); fade.currentTime = 0;");
    let id = layout_id(by_id(&p, "box"));
    let before = p.render_work().boxes_laid_out;
    for (script, opacity) in [
        ("fade.currentTime=250", 0.25), ("fade.playbackRate=2; fade.currentTime=500", 0.5),
        ("fade.effect.updateTiming({duration:2000})", 0.25), ("fade.finish()", 1.), ("fade.cancel()", 1.),
        ("fade.play(); fade.pause(); fade.currentTime=1500", 0.75),
    ] {
        run(&mut p, script);
        assert_eq!(p.paint_tree().find(id).unwrap().style.box_style.fx.opacity, opacity, "{script}");
        assert_eq!(p.render_work().boxes_laid_out, before, "{script}");
    }
    run(&mut p, "fade.cancel(); var size=el.animate([{width:'50px'}, {width:'100px'}], 1000); size.pause()");
    assert_eq!(run(&mut p, "size.currentTime=500; el.offsetWidth"), "75");
    assert_eq!(run(&mut p, "size.cancel(); el.offsetWidth"), "50");
    let after = p.paint_tree().find(id).unwrap().border_box;
    let pixels = makepad_web_paint::rasterize_display_list(p.display_list().unwrap(), &Default::default());
    p.invalidate_render_tree();
    p.host.flush_layout(&mut FixedTextMeasurer);
    p.host.build_frame_display_list();
    assert_eq!(p.paint_tree().find(id).unwrap().border_box, after);
    assert!(makepad_web_paint::rasterize_display_list(p.display_list().unwrap(), &Default::default()).rgba == pixels.rgba);
}

#[test]
fn script_opacity_refresh_keeps_the_sample_and_replay_in_sync_with_full_style() {
    use crate::page::frame_view::tests::{assert_renders_as, load, run};
    use makepad_web_paint::rasterize_display_list;
    let html = "<!doctype html><style>canvas{display:block;background:red}</style>
        <canvas id=box width=40 height=20 style='opacity:.25;--to:.5'></canvas>";
    let (mut p, mut full) = (load(html), load(html));
    for tab in [&mut p, &mut full] {
        run(tab, "
            var old = box.animate({opacity:['var(--to)','var(--to)']}, 1000);
            old.finish();
            var fade = box.animate([{offset:1,opacity:'var(--to)'}], {duration:1000,fill:'both',easing:'steps(4)'});
            fade.pause(); fade.currentTime = 500;");
    }
    let node = by_id(&p, "box");
    let before = p.host.page.full_restyles;
    let boxes = p.render_work().boxes_laid_out;
    for (style, expected, paint_only) in [
        ("opacity:.375;--to:.5", 0.4375, true),
        ("opacity:.5;--to:1", 0.75, false),
        ("opacity:.5;--to:.75", 0.625, false),
    ] {
        full.host.dirty.style = true;
        for tab in [&mut p, &mut full] {
            tab.host.page.dom.set_attr(node, "style", style);
            tab.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
            assert_eq!(tab.paint_tree().find(layout_id(node)).unwrap().style.box_style.fx.opacity, expected);
        }
        assert_eq!(p.host.page.full_restyles, before, "{style}");
        if paint_only { assert_eq!(p.render_work().boxes_laid_out, boxes, "{style}"); }
        assert_renders_as(&p, &full, false, style);
        let pixels = |tab: &crate::PageSession| rasterize_display_list(tab.display_list().unwrap(), &Default::default()).rgba;
        assert!(pixels(&p) == pixels(&full), "{style}");
    }
    for (script, expected) in [
        ("fade.currentTime + ':' + fade.playState + ':' + old.playState", "500:paused:finished"),
        ("fade.finish(); getComputedStyle(box).opacity", "0.75"),
        ("fade.cancel(); getComputedStyle(box).opacity", "0.5"),
        ("old.pause(); old.currentTime = 500; getComputedStyle(box).opacity", "0.75"),
    ] {
        assert_eq!(run(&mut p, script), expected);
        assert_eq!(run(&mut full, script), expected);
    }
}

#[test]
fn script_opacity_refresh_leaves_parent_and_slot_changes_to_full_style() {
    use crate::page::frame_view::tests::{load, run};
    for (slot, edit, opacity) in [
        (false, "stage.style.opacity = '.75'", "0.75"),
        (true, "box.style.opacity = '.5'", "0.25"),
    ] {
        let mut p = load("<!doctype html><x-host id=stage style='display:block;opacity:.25'><div id=box>box</div></x-host>");
        if slot { run(&mut p, "stage.attachShadow({mode:'open'}).innerHTML = '<slot></slot>'"); }
        run(&mut p, "var fade = box.animate({opacity:['inherit','inherit']}, {duration:1000,fill:'both'}); fade.pause()");
        let before = p.host.page.full_restyles;
        assert_eq!(run(&mut p, &format!("{edit}; getComputedStyle(box).opacity")), opacity);
        assert!(p.host.page.full_restyles > before, "{edit}");
    }
}

#[test]
fn stepped_opacity_resamples_edits_and_rejects_other_clocks_and_properties() {
    use crate::page::frame_view::tests::run;
    let mut p = stepped_fade(r#"
        var fade = el.animate([{opacity:0},{opacity:1}], {duration:1000, easing:'steps(4)'});"#);
    let id = layout_id(by_id(&p, "box"));
    assert!(!p.has_pending_raf());
    run(&mut p, "fade.currentTime = 500");
    assert_eq!(p.paint_tree().find(id).unwrap().style.box_style.fx.opacity, 0.5);
    run(&mut p, "fade.effect.setKeyframes([{opacity:1, offset:1}]); el.style.opacity = '0.5'");
    assert_eq!(p.paint_tree().find(id).unwrap().style.box_style.fx.opacity, 0.75);
    for change in [
        "fade.playbackRate = 2",
        "fade.playbackRate = 1; fade.effect.updateTiming({direction:'reverse'})",
        "fade.effect.updateTiming({direction:'normal', iterations:2})",
        "fade.effect.updateTiming({iterations:1, easing:'steps(1000)'})",
        "fade.effect.updateTiming({easing:'steps(4)'}); fade.effect.setKeyframes([{width:'10px'}, {width:'90px'}])",
    ] {
        run(&mut p, change);
        p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
        p.site_frame_gen = Some(p.frame_structure_gen());
        assert!(p.has_pending_raf(), "{change}");
    }
}

#[test]
fn w2c_view_timeline_retains_clip_and_filter_tracks() {
    use makepad_web_types::display_list::{CompositorValue, TimelineBinding};
    let p = page(r#"<!doctype html><style>
        @keyframes reveal {
            from { clip-path:inset(5px); filter:blur(1px) }
            to { clip-path:inset(1px); filter:blur(4px) }
        }
        body { height:2400px }
        div { width:80px; height:40px; background:red; animation:reveal 1s linear infinite; animation-timeline:view() }
        </style><div></div>"#);
    let list = p.display_list().unwrap();
    let mut effects = (false, false);
    for track in &list.compositor_anims {
        assert!(matches!(track.timeline, TimelineBinding::ViewTimeline { start_px, end_px, .. } if start_px < end_px));
        match track.keyframes[0].value {
            CompositorValue::ClipPath(..) => effects.0 = true,
            CompositorValue::Filter(makepad_web_types::FilterOp::Blur(_)) => effects.1 = true,
            _ => {}
        }
    }
    assert_eq!(effects, (true, true), "{:?}", list.compositor_anims);
}
