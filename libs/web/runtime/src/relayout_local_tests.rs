//! Local subtree relayout against full layouts of the same styles.
#![forbid(unsafe_code)]

use crate::hover_fast::tests::{by_id, page};
use crate::tree_build::layout_id;
use crate::{PageSession, RuntimeConfig};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LineItem, PaintNode, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, FontSpec, PageCommand, Size};
use std::sync::Arc;
use std::time::Duration;

const TOC: &str = "<!doctype html><style>body{margin:0} #intro{color:#123456} .t.active{font-weight:bold} .t.wide{letter-spacing:20px}</style>\
    <body><p id=intro>Intro text</p><div id=toc STYLE><ul><li id=i1><a id=a1 class=t href=#s1>One</a></li>\
    <li id=i2><a id=a2 class=t href=#s2>Two two</a><ul><li><a class=t href=#s21>Two one</a></li></ul></li>\
    <li id=i3><a id=a3 class=t href=#s3>Three</a></li></ul></div><p id=after>After text</p></body>";

fn toc(style: &str) -> PageSession {
    page(&TOC.replace("STYLE", style))
}

/// Every box with the fonts its runs use in place of font table indices, which
/// a splice and a full layout number differently.
fn canon(tree: &PaintableTree) -> Vec<(PaintNode, Vec<FontSpec>)> {
    tree.nodes.iter().map(|n| {
        let mut n = n.clone();
        let mut fonts = Vec::new();
        let frags = n.marker.iter_mut().chain(n.lines.iter_mut().flat_map(|l| &mut l.items)
            .filter_map(|i| if let LineItem::Text(t) = i { Some(t) } else { None }));
        for t in frags {
            fonts.push(tree.font_table[t.font_id as usize].clone());
            t.font_id = 0;
        }
        (n, fonts)
    }).collect()
}

/// Asserts that the laid-out tree equals what a full layout of the same styles gives.
fn assert_matches_full_layout(p: &mut PageSession, what: &str) {
    let spliced = canon(p.paint_tree());
    let content_size = p.paint_tree().content_size;
    p.host.dirty.layout = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    let full = canon(p.paint_tree());
    assert_eq!(spliced.len(), full.len(), "{what}: box count");
    for (i, (a, b)) in spliced.iter().zip(&full).enumerate() {
        assert_eq!(a, b, "{what}: box {i} differs from a full layout");
    }
    assert_eq!(content_size, p.paint_tree().content_size, "{what}: content size");
}

fn set_class(p: &mut PageSession, node: NodeId, class: &str) {
    p.host.page.dom.set_attr(node, "class", class);
    p.advance_time(Duration::ZERO, true, &mut FixedTextMeasurer);
}

/// What full passes would replace: an unrelated element's computed style and its box's style.
struct Witness {
    node: NodeId,
    inherited: Arc<makepad_web_css::InheritedStyle>,
    boxed: Arc<makepad_web_css::ComputedStyle>,
}

impl Witness {
    fn of(p: &PageSession, node: NodeId) -> Self {
        let boxed = p.paint_tree().find(layout_id(node)).expect("a box").style.clone();
        Witness { node, inherited: p.host.styles.elements[&node].inherited.clone(), boxed }
    }
    fn restyled(&self, p: &PageSession) -> bool {
        !Arc::ptr_eq(&p.host.styles.elements[&self.node].inherited, &self.inherited)
    }
    fn relaid_out(&self, p: &PageSession) -> bool {
        !Arc::ptr_eq(&p.paint_tree().find(layout_id(self.node)).expect("a box").style, &self.boxed)
    }
}

fn weights(p: &PageSession, node: NodeId) -> Vec<u16> {
    let tree = p.paint_tree();
    let owner = tree.index_of(layout_id(node)).expect("a box");
    tree.nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|i| match i { LineItem::Text(t) if t.owner == owner => Some(tree.font_table[t.font_id as usize].weight), _ => None })
        .collect()
}

/// The lines an inline element's text runs sit on.
fn line_count(p: &PageSession, node: NodeId) -> usize {
    let tree = p.paint_tree();
    let owner = tree.index_of(layout_id(node)).expect("a box");
    let mut tops: Vec<f32> = tree.nodes.iter().flat_map(|n| &n.lines)
        .filter(|l| l.items.iter().any(|i| matches!(i, LineItem::Text(t) if t.owner == owner)))
        .map(|l| l.rect.y).collect();
    tops.dedup();
    tops.len()
}

#[test]
fn toc_bold_class_toggle_matches_full_layout_bit_for_bit() {
    let mut p = toc("");
    let (a2, intro) = (by_id(&p, "a2"), by_id(&p, "intro"));
    assert_eq!(weights(&p, a2), vec![400], "regular before");
    for round in 0..2 {
        for (class, weight) in [("t active", 700), ("t", 400)] {
            // Taken after the last comparison's full layout.
            let witness = Witness::of(&p, intro);
            let fonts = p.paint_tree().font_table.len();
            set_class(&mut p, a2, class);
            assert!(p.paint_tree().font_table.len() <= fonts + 1, "a splice adds at most the one new font");
            assert!(p.host.dirty.attr_nodes.is_empty() && p.host.dirty.local_layout_roots.is_empty(), "nothing left pending");
            assert!(!witness.restyled(&p), "round {round}, {class}: no full restyle");
            assert!(!witness.relaid_out(&p), "round {round}, {class}: no full layout");
            assert_eq!(weights(&p, a2), vec![weight], "round {round}, {class}: weight");
            assert_matches_full_layout(&mut p, class);
        }
    }
}

#[test]
fn wrapping_toc_item_climbs_to_scroll_container_and_matches_full_layout() {
    let mut p = toc("style='width:180px;height:120px;overflow:auto'");
    let (a2, i3, intro) = (by_id(&p, "a2"), by_id(&p, "i3"), by_id(&p, "intro"));
    let witness = Witness::of(&p, intro);
    let i3_y = p.paint_tree().find(layout_id(i3)).expect("i3").border_box.y;
    assert_eq!(line_count(&p, a2), 1);
    set_class(&mut p, a2, "t wide");
    assert!(!witness.restyled(&p), "no full restyle");
    assert!(!witness.relaid_out(&p), "no full layout: the scroll container keeps its size");
    assert_eq!(line_count(&p, a2), 2, "the item wraps");
    assert!(p.paint_tree().find(layout_id(i3)).expect("i3").border_box.y > i3_y, "the next item moves down");
    assert_matches_full_layout(&mut p, "wrapped");
}

#[test]
fn height_change_without_bounded_ancestor_falls_back_to_full_layout() {
    let mut p = toc("style='width:180px'");
    let (a2, after, intro) = (by_id(&p, "a2"), by_id(&p, "after"), by_id(&p, "intro"));
    let witness = Witness::of(&p, intro);
    let after_y = p.paint_tree().find(layout_id(after)).expect("after").border_box.y;
    set_class(&mut p, a2, "t wide");
    assert!(!witness.restyled(&p), "the styles were already exact: no full restyle");
    assert!(witness.relaid_out(&p), "the height change reaches the page: a full layout");
    assert_eq!(line_count(&p, a2), 2, "the item wraps");
    assert!(p.paint_tree().find(layout_id(after)).expect("after").border_box.y > after_y, "later content moves down");
    assert_matches_full_layout(&mut p, "fallback");
}

#[test]
fn intersection_observer_toc_toggle_avoids_full_restyle_and_layout() {
    let html = "<!doctype html><style>body{margin:0} section{height:400px} .t.active{font-weight:bold}</style>\
        <body><div id=toc><ul><li><a id=l1 class=t href=#s1>One</a></li><li><a id=l2 class=t href=#s2>Two</a></li>\
        <li><a id=l3 class=t href=#s3>Three</a></li></ul></div>\
        <section id=s1>one</section><section id=s2>two</section><section id=s3>three</section><section id=s4>four</section>\
        <script>const links = {}; document.querySelectorAll('#toc a').forEach(a => links[a.getAttribute('href').slice(1)] = a);\
        const io = new IntersectionObserver(es => { for (const e of es) if (links[e.target.id]) links[e.target.id].classList.toggle('active', e.isIntersecting); });\
        document.querySelectorAll('section').forEach(s => io.observe(s));</script></body>";
    let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    for _ in 0..3 {
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    let (l1, l3, s4) = (by_id(&p, "l1"), by_id(&p, "l3"), by_id(&p, "s4"));
    assert_eq!(weights(&p, l1), vec![700], "the first section starts in view");
    assert_eq!(weights(&p, l3), vec![400]);
    let witness = Witness::of(&p, s4);
    p.scroll_viewport_to(0., 1000., &mut FixedTextMeasurer);
    for _ in 0..3 {
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    }
    assert_eq!(weights(&p, l1), vec![400], "the first section left the viewport");
    assert_eq!(weights(&p, l3), vec![700], "the third section came into view");
    assert!(!witness.restyled(&p), "the observer's class toggles restyle no whole page");
    assert!(!witness.relaid_out(&p), "and lay out no whole page");
    assert_matches_full_layout(&mut p, "observer toggles");
}

#[test]
fn first_post_parse_attr_toggle_after_inline_script_avoids_reconcile_walk() {
    // Reproduces Wikipedia's inline IntersectionObserver script: `<script>` triggers layout/reconcile
    // during parse; the first post-load class toggle must not trigger a full reconcile walk or restyle.
    let html = "<!doctype html><style>body{margin:0} .a{font-weight:bold}</style>\
        <body><p id=other>other</p><ul><li id=li><a id=link href=#x>Item</a></li></ul>\
        <script>document.getElementById('li').getBoundingClientRect();</script></body>";
    let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    let (li, link, other) = (by_id(&p, "li"), by_id(&p, "link"), by_id(&p, "other"));
    let walks = p.host.page.reconcile_walks;
    let witness = Witness::of(&p, other);
    set_class(&mut p, li, "a");
    assert_eq!(p.host.page.reconcile_walks, walks, "no post-parse meta-refresh reconcile walk on first attr change");
    assert!(!witness.restyled(&p), "no full restyle on first post-parse attr toggle");
    assert!(!witness.relaid_out(&p), "no full layout on first post-parse attr toggle");
    assert_eq!(weights(&p, link), vec![700]);
    assert_matches_full_layout(&mut p, "first post-parse attr toggle");
}
