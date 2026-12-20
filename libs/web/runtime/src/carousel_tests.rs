#![forbid(unsafe_code)]
//! The carousel tests: boxes, counters, active markers, buttons, activation and focus.
use super::CarouselTarget;
use crate::interaction::carousel_active::{self, anchor_targets, current_anchor};
use crate::tree_build::layout_id;
use crate::{PageSession, RuntimeConfig};
use makepad_web_css::{ComputedStyle, PseudoElement};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LineItem, PaintNode};
use makepad_web_types::{FixedTextMeasurer, PageCommand, Point, Rect, Size, WebInputEvent};

fn page(html: &str) -> PageSession {
    let mut page = PageSession::new(Size::new(400., 300.), RuntimeConfig { enable_js: false, ..RuntimeConfig::default() });
    page.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    page
}

fn text(node: &PaintNode) -> String {
    node.lines.iter().flat_map(|l| &l.items).filter_map(|i| if let LineItem::Text(t) = i { Some(t.text.as_str()) } else { None }).collect()
}

fn node_id(page: &PageSession, id: &str) -> NodeId {
    let dom = &page.host.page.dom;
    dom.get_element_by_id(page.host.page.doc, id).expect("element by id")
}

#[test]
fn carousel_scroll_marker_group_before_after_and_counters() {
    let mut p = page("<style>body{margin:0}\
        #s{overflow:hidden;width:100px;height:100px;scroll-marker-group:after;counter-reset:item}\
        #s::scroll-marker-group{display:flex;height:20px}\
        .i{height:100px}.i::scroll-marker{content:counter(item);counter-increment:item;width:20px;height:20px}\
        #t{overflow:hidden;width:100px;height:50px;scroll-marker-group:before}\
        #t::scroll-marker-group{display:block;height:10px}#t>.i{display:flex}\
        #u{overflow:hidden;width:100px;height:10px;scroll-marker-group:after}#u::scroll-marker-group{position:absolute}\
        .j{height:10px}.j::scroll-marker{content:'';display:inline-block;width:10px;height:10px}</style>\
        <div id=s><div class=i></div><div class=i></div><div class=i></div></div><div id=t><div class=i></div></div>\
        <div id=u><div class=j></div><div class=j></div><div class=j></div></div>");
    let (s, t) = (node_id(&p, "s"), node_id(&p, "t"));
    let carousel = &p.host.page.pictures.carousel;
    let sb = &carousel.scrollers[&s];
    assert_eq!(sb.markers.len(), 3, "one marker per item of #s");
    let tb = &carousel.scrollers[&t];
    assert_eq!(tb.markers.len(), 1, "#t's item marks #t's group, not #s's");
    assert_eq!(tb.markers[0].style.box_style.display, makepad_web_css::Display::Inline,
        "a flex item's marker is the block group's inline child, not blockified by its originating element");
    let tree = p.paint_tree();
    let group = tree.find(sb.group.as_ref().unwrap().id).expect("#s's group box");
    assert_eq!((group.border_box.y, group.border_box.height), (100., 20.), "an `after` group follows its scroll container");
    let texts: Vec<String> = sb.markers.iter().map(|m| text(tree.find(m.id).expect("marker box"))).collect();
    assert_eq!(texts, ["1", "2", "3"], "marker counters read as at their originating elements");
    let tg = tree.find(tb.group.as_ref().unwrap().id).expect("#t's group box");
    let tbox = tree.find(crate::tree_build::layout_id(t)).unwrap();
    assert_eq!((tg.border_box.y, tbox.border_box.y), (120., 130.), "a `before` group precedes its scroll container");
    // An in-flow group has size containment; an out-of-flow one sizes to its markers.
    let u = &p.host.page.pictures.carousel.scrollers[&node_id(&p, "u")];
    assert_eq!(tree.find(u.group.as_ref().unwrap().id).map(|g| g.border_box.width), Some(30.), "an absolute group shrink-wraps its markers");
    // `getComputedStyle(el, "::scroll-marker-group")` reads the style the box was built with.
    let group_style = super::carousel_pseudo_style(&p.host, s, PseudoElement::ScrollMarkerGroup).expect("#s's group style");
    assert_eq!(group_style.box_style.display, makepad_web_css::Display::Flex);
    let item = p.host.page.pictures.carousel.scrollers[&s].markers[0].target.owner();
    assert!(super::carousel_pseudo_style(&p.host, item, PseudoElement::ScrollMarkerGroup).is_none(), "an item is no scroll container");
    assert!(super::carousel_pseudo_style(&p.host, item, PseudoElement::ScrollMarker).is_some(), "an item's marker style");
    // The group's box keeps its layout id across a restyle.
    let id = sb.group.as_ref().unwrap().id;
    p.host.dirty.style = true;
    p.host.ensure_layout_for_js();
    assert_eq!(p.host.page.pictures.carousel.scrollers[&s].group.as_ref().unwrap().id, id);
    assert!(matches!(p.host.input.carousel.hit_map.get(&id), Some(CarouselTarget::Group { .. })));
}

/// Lays out what is pending and settles the carousel states, as a frame does.
fn settle(p: &mut PageSession) {
    p.host.ensure_layout_for_js();
    carousel_active::frame_reconcile(&mut p.host);
}

#[test]
fn computed_style_of_scroll_marker_reports_state() {
    let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    let html = "<style>#s{overflow:auto;width:100px;height:100px;scroll-marker-group:after}
        .item{height:100px}.item::scroll-marker{content:'';color:red}
        .item::scroll-marker:target-current{color:green}
        #s::scroll-button(down){content:'v'}#s::scroll-button(*):disabled{opacity:0.5}</style>
        <div id=s><div id=a class=item></div><div id=b class=item></div></div>";
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    let scroller = node_id(&p, "s");
    p.host.scroll_to(Some(layout_id(scroller)), Point::new(0., 100.), false);
    settle(&mut p);
    let source = "['a','b'].map(id => getComputedStyle(document.getElementById(id),'::scroll-marker').color)
        .concat(getComputedStyle(document.getElementById('s'),'::scroll-button(down)').opacity).join('|')";
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    let (ok, value) = events.into_iter().find_map(|event| match event {
        crate::RuntimeEvent::Page(makepad_web_types::PageEvent::EvalResult { ok, value, .. }) => Some((ok, value)),
        _ => None,
    }).expect("computed style query");
    assert!(ok, "{value}");
    assert_eq!(value, "rgb(255, 0, 0)|rgb(0, 128, 0)|0.5");
    let active = node_id(&p, "b");
    p.host.page.dom.set_attr(active, "class", "unmarked");
    assert!(super::carousel_pseudo_style(&p.host, active, PseudoElement::ScrollMarker).is_none(),
        "a DOM mutation invalidates the previously active marker's cached style");
}

fn markers(p: &PageSession, s: NodeId) -> Vec<CarouselTarget> {
    p.host.page.pictures.carousel.scrollers[&s].markers.iter().map(|m| m.target).collect()
}

/// The laid-out width of each marker of `s`'s group: the tests style each state with its own width.
fn marker_widths(p: &PageSession, s: NodeId) -> Vec<f32> {
    let tree = p.paint_tree();
    p.host.page.pictures.carousel.scrollers[&s].markers.iter().map(|m| tree.find(m.id).map_or(-1., |n| n.border_box.width)).collect()
}

fn button_width(p: &PageSession, s: NodeId, dir: PseudoElement) -> f32 {
    let b = p.host.page.pictures.carousel.find(CarouselTarget::ScrollButton { scroller: s, dir }).expect("the scroll button");
    p.paint_tree().find(b.id).map_or(-1., |n| n.border_box.width)
}

fn scroll_offset(p: &PageSession, s: NodeId) -> Point {
    p.paint_tree().find(layout_id(s)).expect("the scroll container").scroll_offset
}

fn input(p: &mut PageSession, event: WebInputEvent) {
    p.handle_command(PageCommand::Input(event), &mut FixedTextMeasurer);
}

fn click_marker(p: &mut PageSession, target: CarouselTarget) {
    let id = p.host.page.pictures.carousel.find(target).expect("the marker").id;
    let r = p.paint_tree().find(id).expect("the marker box").border_box;
    click_point(p, r.x + r.width / 2., r.y + r.height / 2.);
}

fn click_point(p: &mut PageSession, x: f32, y: f32) {
    input(p, WebInputEvent::MouseMove { x, y });
    input(p, WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 });
    input(p, WebInputEvent::MouseUp { x, y, button: 0 });
}

fn key(p: &mut PageSession, key: &str) {
    key_shift(p, key, false);
}

fn key_shift(p: &mut PageSession, key: &str, shift: bool) {
    let (key, code) = (key.to_string(), key.to_string());
    input(p, WebInputEvent::KeyDown { key, code, shift, ctrl: false, alt: false, meta: false });
}

#[test]
fn carousel_target_current_before_after_updates_on_scroll_and_activation() {
    let mut p = page("<style>body{margin:0}#s{overflow:auto;width:100px;height:100px;scroll-marker-group:after}\
        #s::scroll-marker-group{display:block;height:10px}.i{height:100px}\
        .i::scroll-marker{content:'';display:inline-block;width:5px;height:10px}\
        .i::scroll-marker:target-current{width:30px}.i::scroll-marker:target-before{width:10px}\
        .i::scroll-marker:target-after{width:20px}</style>\
        <div id=s><div class=i></div><div class=i></div><div class=i></div></div>");
    let s = node_id(&p, "s");
    settle(&mut p);
    assert_eq!(marker_widths(&p, s), [30., 20., 20.], "at the scroll start the first marker is :target-current, the rest :target-after");
    p.host.scroll_to(Some(layout_id(s)), Point::new(0., 200.), false);
    settle(&mut p);
    assert_eq!(marker_widths(&p, s), [10., 10., 30.], "at the end the last marker is current, the rest :target-before");
    p.host.scroll_to(Some(layout_id(s)), Point::new(0., 120.), false);
    settle(&mut p);
    assert_eq!(marker_widths(&p, s), [10., 30., 20.], "the marker whose target aligns nearest the offset is current");
    let first = markers(&p, s)[0];
    p.carousel_activate(first);
    settle(&mut p);
    assert_eq!(scroll_offset(&p, s).y, 0., "activating a marker scrolls its target to the scrollport start");
    assert_eq!(marker_widths(&p, s), [30., 20., 20.], "the activated marker becomes current");
}

#[test]
fn carousel_scroll_buttons_step_distance_and_disabled_at_edges() {
    let mut p = page("<style>body{margin:0}#s{overflow:auto;width:100px;height:100px}\
        #s::scroll-button(block-start){content:'^';appearance:none;width:20px;padding:0;border:0}\
        #s::scroll-button(block-end){content:'v';appearance:none;width:20px;padding:0;border:0}\
        #s::scroll-button(block-start):disabled,#s::scroll-button(block-end):disabled{width:9px}\
        .i{height:100px}#r{display:flex;flex-direction:row-reverse;overflow:auto;width:100px;height:20px}\
        #r>div{flex:none;width:100px}#r::scroll-button(inline-start){content:'<'}#r::scroll-button(inline-end){content:'>'}</style>\
        <div id=s><div class=i></div><div class=i></div><div class=i></div></div><div id=r><div></div><div></div><div></div></div>");
    let (s, r) = (node_id(&p, "s"), node_id(&p, "r"));
    let (up, down) = (PseudoElement::ScrollButtonBlockStart, PseudoElement::ScrollButtonBlockEnd);
    let button = |dir| CarouselTarget::ScrollButton { scroller: s, dir };
    settle(&mut p);
    assert_eq!((button_width(&p, s, up), button_width(&p, s, down)), (9., 20.), "at the scroll start only block-end is enabled");
    p.carousel_activate(button(up));
    assert_eq!(scroll_offset(&p, s).y, 0., "a :disabled button does nothing");
    p.carousel_activate(button(down));
    assert_eq!(scroll_offset(&p, s).y, 85., "a scroll button scrolls 85% of the scrollport");
    settle(&mut p);
    assert_eq!((button_width(&p, s, up), button_width(&p, s, down)), (20., 20.), "mid-way both are enabled");
    p.carousel_activate(button(down));
    p.carousel_activate(button(down));
    assert_eq!(scroll_offset(&p, s).y, 200., "the step clamps at the end of the scroll range");
    settle(&mut p);
    assert_eq!((button_width(&p, s, up), button_width(&p, s, down)), (20., 9.), "at the end only block-start is enabled");
    p.carousel_activate(button(up));
    assert_eq!(scroll_offset(&p, s).y, 115.);
    // A `row-reverse` scroller starts at its right end and scrolls left, as layout ranges it.
    let disabled = |dir| p.host.input.carousel.disabled.get(&(r, dir)).copied();
    assert_eq!((disabled(PseudoElement::ScrollButtonInlineStart), disabled(PseudoElement::ScrollButtonInlineEnd)), (Some(false), Some(true)),
        "a reversed scroller at its start can move left (inline-start) only");
}

#[test]
fn carousel_column_scroll_markers_activate_multicol_columns() {
    let mut p = page("<style>body{margin:0}#s{overflow:auto;width:100px;height:50px;scroll-marker-group:after}\
        #s::column::scroll-marker{content:'';display:inline-block;width:5px;height:5px}\
        #w{width:300px;height:50px}</style><div id=s><div id=w></div></div>");
    let s = node_id(&p, "s");
    p.host.ensure_layout_for_js();
    // Multicol fragmentation fills `column_boxes`; here the container gets three 100px columns.
    let fragment = |p: &mut PageSession| {
        let tree = &mut p.host.paint_tree;
        let index = tree.index_of(layout_id(s)).expect("the scroll container");
        let origin = tree.nodes[index].padding_box;
        tree.nodes[index].edit_rare(|r| r.column_boxes = (0..3).map(|i| Rect::new(origin.x + 100. * i as f32, origin.y, 100., 50.)).collect());
    };
    fragment(&mut p);
    // The frame's reconciliation sees the new columns and restyles, which makes their markers.
    assert!(carousel_active::update_states(&mut p.host), "a layout with new columns asks for a restyle");
    p.host.dirty.style = true;
    p.host.ensure_layout_for_js();
    fragment(&mut p);
    let columns = markers(&p, s);
    assert_eq!(columns, (0..3).map(|column_idx| CarouselTarget::ColumnMarker { scroller: s, multicol: s, column_idx }).collect::<Vec<_>>(),
        "one ::column::scroll-marker per column, in the container's group");
    p.carousel_activate(columns[2]);
    assert_eq!(scroll_offset(&p, s).x, 200., "a column marker scrolls its column to the scrollport start");
    assert_eq!(p.host.input.carousel.active_by_group.get(&s), Some(&2), "and becomes the active marker");
    p.host.scroll_to(Some(layout_id(s)), Point::new(90., 0.), false);
    assert_eq!(p.host.input.carousel.active_by_group.get(&s), Some(&1), "the column aligned nearest the offset is active");
}

#[test]
fn carousel_scroll_target_group_tracks_anchor_href_targets() {
    let mut p = page("<style>body{margin:0}#nav{scroll-target-group:auto;position:fixed;top:0}section{height:300px}</style>\
        <nav id=nav><a id=a1 href='#s1'>1</a><a id=a2 href='#s2'>2</a><a href='#missing'>x</a><a>y</a></nav>\
        <section id=s1></section><section id=s2></section><section id=s3></section>");
    let [nav, a1, a2, s1, s2] = ["nav", "a1", "a2", "s1", "s2"].map(|id| node_id(&p, id));
    let anchors = anchor_targets(&p.host, nav);
    assert_eq!(anchors, [CarouselTarget::AnchorTarget { group: nav, anchor: a1, target: s1 }, CarouselTarget::AnchorTarget { group: nav, anchor: a2, target: s2 }],
        "only the links whose fragment names an element of the document, in tree order");
    settle(&mut p);
    assert_eq!(current_anchor(&p.host, nav), Some(anchors[0]), "at the scroll start the first link's target is current");
    p.host.scroll_to(None, Point::new(0., 280.), false);
    assert_eq!(current_anchor(&p.host, nav), Some(anchors[1]), "scrolling to #s2 makes its link current");
    p.host.scroll_to(None, Point::new(0., 600.), false);
    assert_eq!(current_anchor(&p.host, nav), Some(anchors[1]), "past the last target its link stays current");
    p.host.scroll_to(None, Point::new(0., 100.), false);
    assert_eq!(current_anchor(&p.host, nav), Some(anchors[0]));
}

#[test]
fn carousel_tabs_vs_links_keyboard_focus_navigation() {
    let mut p = page("<style>body{margin:0}.s{overflow:auto;width:100px;height:100px}\
        #t{scroll-marker-group:after tabs}#l{scroll-marker-group:after links}\
        .s::scroll-marker-group{display:block;height:20px}.i{height:100px}\
        .i::scroll-marker{content:'';display:inline-block;width:20px;height:20px}</style>\
        <div class=s id=t><div class=i></div><div class=i></div><div class=i></div></div>\
        <div class=s id=l><div class=i></div><div class=i></div></div><button id=b>b</button>");
    let (t, l, b) = (node_id(&p, "t"), node_id(&p, "l"), node_id(&p, "b"));
    settle(&mut p);
    let (tabs, links) = (markers(&p, t), markers(&p, l));
    click_marker(&mut p, tabs[0]);
    assert_eq!(p.host.input.focus, Some(t), "a tabs marker takes focus for its scroll container");
    assert_eq!(p.host.input.carousel.focused_pseudo, Some(tabs[0]));
    key(&mut p, "ArrowDown");
    assert_eq!(p.host.input.carousel.focused_pseudo, Some(tabs[1]), "an arrow key moves focus to the next tab");
    assert_eq!(scroll_offset(&p, t).y, 100., "and activates it");
    key(&mut p, "End");
    assert_eq!((p.host.input.carousel.focused_pseudo, scroll_offset(&p, t).y), (Some(tabs[2]), 200.), "End goes to the last tab");
    key(&mut p, "ArrowRight");
    assert_eq!((p.host.input.carousel.focused_pseudo, scroll_offset(&p, t).y), (Some(tabs[0]), 0.), "focus wraps to the first tab");
    click_marker(&mut p, links[1]);
    let focus = |p: &PageSession| (p.host.input.focus, p.host.input.carousel.focused_pseudo);
    assert_eq!(focus(&p), (None, None), "a links marker is a link: clicking it focuses neither an element nor itself");
    assert_eq!(scroll_offset(&p, l).y, 100., "clicking a link marker activates it");
    key(&mut p, "ArrowUp");
    assert_eq!(scroll_offset(&p, t).y, 0., "arrow keys then scroll no carousel");
    key(&mut p, "Tab");
    assert_eq!(focus(&p), (Some(b), None), "following the link resumes at its target in DOM order");
    // Tab stops at the tabs group's active marker, at every link marker, then at the next element.
    key(&mut p, "Tab");
    assert_eq!(focus(&p), (Some(t), Some(tabs[0])), "Tab reaches only the active tab");
    key(&mut p, "Tab");
    assert_eq!(focus(&p), (None, Some(links[0])), "then each link marker");
    key(&mut p, "Tab");
    key(&mut p, "Tab");
    assert_eq!(focus(&p), (Some(b), None), "focus moving to an element leaves no marker focused");
    key_shift(&mut p, "Tab", true);
    key_shift(&mut p, "Tab", true);
    assert_eq!(focus(&p), (None, Some(links[0])), "Shift+Tab goes back through the link markers");
    key(&mut p, "Enter");
    assert_eq!((scroll_offset(&p, l).y, focus(&p)), (0., (None, None)), "Enter follows a link marker, which keeps no focus");
}

#[test]
fn pseudo_containers_skip_originator_except_root() {
    fn entries(p: &PageSession, id: &str) -> Vec<makepad_web_css::ContainerEntry> {
        let h = &p.host;
        super::pseudo_containers(&h.styles, &h.base_styles, &h.page.dom, h.page.doc, node_id(p, id), false)
    }
    let mut p = page("<style>#c{container:outer / inline-size}#s{container:inner / inline-size}</style>
        <div id=c><div id=s><span id=t></span></div></div>");
    let names = |id| entries(&p, id).into_iter().map(|e| e.names.join(" ")).collect::<Vec<_>>();
    assert_eq!(names("s"), ["outer"]);
    assert_eq!(names("t"), ["outer", "inner"]);
    let outer = node_id(&p, "c");
    let mut base = ComputedStyle::clone(&p.host.styles.elements[&outer]);
    base.box_style.fx_mut().container_names = vec!["base".into()];
    p.host.base_styles.elements.insert(outer, base);
    let entry = entries(&p, "s").pop().unwrap();
    assert_eq!(entry.names, ["base"]);
    assert_eq!(entry.size, p.host.styles.containers[&outer].size);
    let root = page("<html id=r><style>:root{container:rootbox / inline-size}</style></html>");
    let at_root = entries(&root, "r");
    assert_eq!(at_root.len(), 1);
    assert_eq!(at_root.last().unwrap().names, ["rootbox"]);
    let empty = entries(&page("<div id=s></div>"), "s");
    assert_eq!((empty.len(), empty.capacity()), (0, 0));
}

#[test]
fn update_anchors_sets_and_clears_target_bits() {
    use makepad_web_dom::PseudoState as S;
    let mut p = page("<style>body{margin:0}nav{scroll-target-group:auto;position:fixed}section{height:300px}
        a:target-current{--current:yes}</style>
        <nav id=g><a id=a0 href='#s0'>0</a><a id=a1 href='#s1'>1</a><a id=a2 href='#s2'>2</a></nav>
        <section id=s0></section><section id=s1></section><section id=s2></section>");
    let [g, a0, a1, a2] = ["g", "a0", "a1", "a2"].map(|id| node_id(&p, id));
    let bits = |p: &PageSession| [a0, a1, a2].map(|a| S(p.host.page.dom.element_data(a).unwrap().pseudo.0
        & (S::TARGET_CURRENT.0 | S::TARGET_BEFORE.0 | S::TARGET_AFTER.0)));
    p.host.scroll_to(None, Point::new(0., 300.), false);
    settle(&mut p);
    assert_eq!(bits(&p), [S::TARGET_BEFORE, S::TARGET_CURRENT, S::TARGET_AFTER]);
    let current = crate::selector_query::parse_query_selector(":TARGET-CURRENT").unwrap();
    for a in [a0, a1, a2] {
        assert_eq!(current.matches_node(&p.host, None, p.host.page.doc, None, a), a == a1);
        assert_eq!(p.host.styles.elements[&a].custom_properties.contains_key("--current"), a == a1);
    }
    let gen = p.host.page.dom.generation();
    assert!(!carousel_active::update_anchors(&mut p.host));
    assert_eq!(p.host.page.dom.generation(), gen);
    p.host.scroll_to(None, Point::new(0., 600.), false);
    settle(&mut p);
    assert_eq!(bits(&p), [S::TARGET_BEFORE, S::TARGET_BEFORE, S::TARGET_CURRENT]);
    p.host.page.dom.remove_child(g, a2).unwrap();
    assert!(carousel_active::update_anchors(&mut p.host));
    assert_eq!(bits(&p), [S::TARGET_BEFORE, S::TARGET_CURRENT, S::default()]);
    assert!(!p.host.input.carousel.anchor_bits.contains(&a2));
}

#[test]
fn column_boxes_of_uses_anonymous_content_box() {
    let p = page("<style>body,fieldset{margin:0;border:0}fieldset{padding:7px 0 0 5px}
        .cols{width:90px;columns:3;column-gap:0}.cols>div{height:20px}</style>
        <fieldset class=cols id=f><div></div><div></div><div></div></fieldset>
        <div id=parent><div class=cols id=nested><div></div><div></div><div></div></div></div>");
    let tree = p.paint_tree();
    let node = |id| tree.find(layout_id(node_id(&p, id))).unwrap();
    let fieldset = node("f");
    assert!(fieldset.column_boxes().is_empty());
    assert_eq!(super::column_boxes_of(tree, fieldset), [5., 35., 65.].map(|x| Rect::new(x, 7., 30., 20.)));
    let mut own = fieldset.clone();
    own.edit_rare(|r| r.column_boxes = vec![Rect::new(1., 2., 3., 4.)]);
    assert_eq!(super::column_boxes_of(tree, &own), own.column_boxes());
    assert!(!node("nested").column_boxes().is_empty());
    assert!(super::column_boxes_of(tree, node("parent")).is_empty());
}

#[test]
fn inert_marker_and_group_prevent_press_and_activation() {
    let mut p = page("<style>.s{overflow:auto;width:80px;height:60px;scroll-marker-group:after}
        .s::scroll-marker-group{display:block}#g::scroll-marker-group{interactivity:inert}
        .s div{height:60px}.s div::scroll-marker{content:'x'}.off::scroll-marker{interactivity:inert}#m>div{interactivity:inert}.on::scroll-marker{interactivity:auto}</style>
        <div class=s id=g><div></div><div></div><div class=on></div></div><div class=s id=m><div></div><div class=off></div><div></div></div>");
    settle(&mut p);
    for id in ["g", "m"] {
        let scroller = node_id(&p, id);
        let marker = markers(&p, scroller)[1];
        assert!(!p.carousel_press(marker, &mut Vec::new()));
        p.carousel_activate(marker);
        assert_eq!(scroll_offset(&p, scroller), Point::ZERO);
        assert!(!p.host.input.carousel.pinned_by_group.contains_key(&scroller));
        assert_eq!(p.host.input.carousel.pressed_pseudo, None);
        let enabled = markers(&p, scroller)[2];
        assert!(p.carousel_press(enabled, &mut Vec::new()));
        p.carousel_activate(enabled);
        assert!(scroll_offset(&p, scroller).y > 0.);
        p.host.input.carousel.pressed_pseudo = None;
    }
}

#[test]
fn marker_activation_uses_target_snap_alignment() {
    let mut p = page("<style>#s{height:100px;overflow:auto;scroll-marker-group:before}
        #s div{height:40px}#s div::scroll-marker{content:'x'}#end{scroll-snap-align:end}
        #mid{scroll-snap-align:center start}</style><div id=s><section style='height:180px'></section>
        <div id=end></div><div id=mid></div><section style='height:140px'></section></div>");
    settle(&mut p);
    let s = node_id(&p, "s");
    let targets = markers(&p, s);
    for (index, id, css, offset) in [(0, "end", "end", 120.), (1, "mid", "center start", 190.)] {
        let style = &p.host.styles.elements[&node_id(&p, id)];
        assert_eq!(style.box_style.ext.as_ref().unwrap().extra(makepad_web_css::PropId::ScrollSnapAlign), Some(css));
        p.carousel_activate(targets[index]);
        assert_eq!(scroll_offset(&p, s).y, offset);
    }
}

#[test]
fn activating_column_marker_starts_tab_in_its_column() {
    let mut p = page("<style>#s{columns:1;column-fill:auto;column-gap:0;width:100px;height:40px;overflow:auto;scroll-marker-group:before tabs}
        #s::column::scroll-marker{content:'*'} #s>button{display:block;width:40px;height:40px}</style>
        <div id=s><button>a</button><button id=b>b</button><button>c</button></div>");
    settle(&mut p);
    let s = node_id(&p, "s");
    let target = markers(&p, s)[1];
    p.carousel_focus(target, &mut Vec::new());
    key(&mut p, "Enter");
    key(&mut p, "Tab");
    assert_eq!(p.host.input.focus, Some(node_id(&p, "b")));
    assert!(p.host.input.focus_nav_start.is_none());
}

#[test]
fn nested_column_markers_belong_to_nearest_scroll_group() {
    let mut p = page("<style>#outer{width:100px;height:50px;overflow:auto;scroll-marker-group:before}
        .multi{columns:1;column-fill:auto;column-gap:0;width:100px;height:50px;margin-left:30px}
        .multi>div{height:50px}.multi::column::scroll-marker{content:'*'} #inner{overflow:auto}</style>
        <div id=outer><div class=multi id=m><div></div><div></div></div>
        <div class=multi id=inner><div></div><div></div></div></div>");
    settle(&mut p);
    let s = node_id(&p, "outer");
    let m = node_id(&p, "m");
    let targets = markers(&p, s);
    assert_eq!(targets, (0..2).map(|column_idx| CarouselTarget::ColumnMarker { scroller: s, multicol: m, column_idx }).collect::<Vec<_>>());
    p.carousel_activate(targets[1]);
    assert_eq!(scroll_offset(&p, s).x, 130.);
}

#[test]
fn element_marker_click_starts_tab_at_target_or_its_descendant() {
    let mut p = page("<style>body{margin:0}#s{overflow:auto;scroll-marker-group:before}
        #s::scroll-marker-group{height:30px}section::scroll-marker{content:'box';display:inline-block;width:40px;height:20px}</style>
        <div id=s><section tabindex=0 id=a></section><section tabindex=-1><button id=b>go</button></section></div>");
    settle(&mut p);
    let s = node_id(&p, "s");
    let targets = markers(&p, s);
    for (marker, id) in targets.into_iter().zip(["a", "b"]) {
        click_marker(&mut p, marker);
        key(&mut p, "Tab");
        assert_eq!(p.host.input.focus, Some(node_id(&p, id)));
    }
}

#[test]
fn contents_marker_text_receives_activation_in_its_group() {
    let mut p = page("<style>body{margin:0}#s{overflow:auto;height:60px;scroll-marker-group:before}
        #s::scroll-marker-group{height:20px}.i{height:60px;interactivity:inert}.i::scroll-marker{content:'X';display:contents}</style>
        <div id=s><div class=i></div><div class=i></div></div>");
    settle(&mut p);
    let s = node_id(&p, "s");
    let id = p.host.page.pictures.carousel.scrollers[&s].markers[1].id;
    let rect = p.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .find_map(|it| match it { makepad_web_layout::LineItem::Text(t) if t.node == Some(id) => Some(t.rect), _ => None })
        .expect("second marker's text fragment");
    click_point(&mut p, rect.x + rect.width * 0.5, rect.y + rect.height * 0.5);
    assert_eq!(scroll_offset(&p, s).y, 60.);
}
