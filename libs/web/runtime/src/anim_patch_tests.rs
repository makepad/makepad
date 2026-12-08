//! Paint-only transition sampling against full restyles and layouts.
#![forbid(unsafe_code)]

use crate::hover_fast::tests::{by_id, center, hover, page, runs_of};
use crate::tree_build::layout_id;
use makepad_web_types::{Color, FixedTextMeasurer};
use std::time::Duration;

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
