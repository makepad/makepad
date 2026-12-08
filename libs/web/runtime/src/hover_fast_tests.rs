//! Incremental `:hover` restyles, and the page helpers other tests share.
#![forbid(unsafe_code)]

use crate::tree_build::layout_id;
use crate::{PageSession, RuntimeConfig};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LineItem, TextFragment};
use makepad_web_types::{Color, FixedTextMeasurer, PageCommand, Point, Size, WebInputEvent};
use std::sync::Arc;

pub(crate) fn page(html: &str) -> PageSession {
    let config = RuntimeConfig { enable_js: false, ..RuntimeConfig::default() };
    let mut page = PageSession::new(Size::new(400., 300.), config);
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    // A manual clock: transitions advance only with `advance_time`.
    page.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    page
}

pub(crate) fn by_id(page: &PageSession, id: &str) -> NodeId {
    let dom = &page.host.page.dom;
    dom.descendants(page.host.page.doc).find(|&n| dom.get_attr(n, "id") == Some(id)).expect("element with id")
}

/// The middle of an element's first box.
pub(crate) fn center(page: &PageSession, node: NodeId) -> Point {
    let b = page.paint_tree().find(layout_id(node)).expect("a box").border_box;
    Point::new(b.x + b.width / 2., b.y + b.height / 2.)
}

pub(crate) fn hover(page: &mut PageSession, at: Point) {
    page.handle_command(PageCommand::Input(WebInputEvent::MouseMove { x: at.x, y: at.y }), &mut FixedTextMeasurer);
}

/// The text runs whose style is the element's own box.
pub(crate) fn runs_of(page: &PageSession, node: NodeId) -> Vec<TextFragment> {
    let tree = page.paint_tree();
    let owner = tree.index_of(layout_id(node)).expect("a box");
    tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|i| match i { LineItem::Text(t) if t.owner == owner => Some(t.clone()), _ => None })
        .collect()
}

#[test]
fn fast_hover_works_with_sibling_is_attr_table_and_container_rules() {
    let mut p = page("<!doctype html><style>.cdx-button:is(:hover,:focus){color:#f00} .cb:hover + .lbl{background-color:yellow}\
        [role=\"button\"]:hover{color:#0f0} a{color:#00f;text-decoration:none} a:hover{color:#f00;text-decoration:underline}\
        .cq{container-type:inline-size} @container (min-width: 100px){.cq p{color:#123456}}</style>\
        <body style='margin:0'><div class=cq><p id=inner>contained</p></div>\
        <table border=1 cellpadding=4><tr><td id=cell><a id=link href=#x>link text</a></td></tr></table></body>");
    let (link, cell, inner) = (by_id(&p, "link"), by_id(&p, "cell"), by_id(&p, "inner"));
    let filter = crate::style_inval::HoverFilter::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!filter.has_nonlocal_hover);
    assert!(!p.host.styles.containers.is_empty(), "the page has a query container");
    let layout_gen = p.host.paint_cache.layout_gen;
    let unrelated = p.host.styles.elements[&inner].inherited.clone();
    let cell_padding = p.paint_tree().find(layout_id(cell)).expect("cell").padding_box;
    assert!(runs_of(&p, link).iter().all(|t| t.color == Color::rgb(0, 0, 255) && !t.decoration.underline));
    let at = center(&p, link);
    hover(&mut p, at);
    assert!(p.host.input.hovered_url.is_some(), "the pointer is over the link");
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "no full layout");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&inner].inherited, &unrelated), "no full restyle");
    let runs = runs_of(&p, link);
    assert!(!runs.is_empty() && runs.iter().all(|t| t.color == Color::rgb(255, 0, 0) && t.decoration.underline), "{runs:?}");
    assert_eq!(p.paint_tree().find(layout_id(cell)).expect("cell").padding_box, cell_padding, "table hints kept");
    assert_eq!(p.host.styles.elements[&inner].inherited.color, Color::rgb(0x12, 0x34, 0x56), "container rule kept");
    hover(&mut p, Point::new(390., 290.));
    assert!(runs_of(&p, link).iter().all(|t| t.color == Color::rgb(0, 0, 255) && !t.decoration.underline), "unhover restores");
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "still no full layout");
}

#[test]
fn fast_hover_patches_sibling_target_incrementally() {
    let mut p = page("<style>.cb:hover + .lbl{background-color:yellow}</style>\
        <body style='margin:0'><div id=cb class=cb style='height:20px'>cb</div><div id=lbl class=lbl style='height:20px'>lbl</div>\
        <div id=other style='height:20px'>other</div></body>");
    let (cb, lbl, other) = (by_id(&p, "cb"), by_id(&p, "lbl"), by_id(&p, "other"));
    let layout_gen = p.host.paint_cache.layout_gen;
    let untouched = p.host.styles.elements[&other].inherited.clone();
    let bg = |p: &PageSession| p.paint_tree().find(layout_id(lbl)).expect("label").style.box_style.background_color;
    assert_ne!(bg(&p), Color::rgb(255, 255, 0));
    let at = center(&p, cb);
    hover(&mut p, at);
    assert_eq!(bg(&p), Color::rgb(255, 255, 0), "the `+` target repaints");
    assert_eq!(p.host.styles.elements[&lbl].box_style.background_color, Color::rgb(255, 255, 0));
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "no layout");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &untouched), "no full restyle");
    let at = center(&p, other);
    hover(&mut p, at);
    assert_ne!(bg(&p), Color::rgb(255, 255, 0), "leaving restores it");
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen);
}

#[test]
fn color_hover_inside_border_collapse_table_stays_fast() {
    let mut p = page("<!doctype html><style>table{border-collapse:collapse} a{color:#00f} a:hover{color:#f00}</style>\
        <body style='margin:0'><p id=other>other</p>\
        <table><tr><td><a id=link href=#x>cell link</a></td></tr></table></body>");
    let (link, other) = (by_id(&p, "link"), by_id(&p, "other"));
    let layout_gen = p.host.paint_cache.layout_gen;
    let untouched = p.host.styles.elements[&other].inherited.clone();
    let at = center(&p, link);
    hover(&mut p, at);
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "inline <a> inside border-collapse table skips full layout");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &untouched), "no full restyle");
    assert!(runs_of(&p, link).iter().all(|t| t.color == Color::rgb(255, 0, 0)));
}
