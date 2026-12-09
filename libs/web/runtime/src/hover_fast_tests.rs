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
fn hover_filter_handles_hover_inside_has_and_not_has_with_sibling() {
    let depth = 18;
    let mut p = page(&format!("<style>.KYaZsb:hover:has(.wL7MCd:hover){{background:red}}
        .KEVENd:hover:not(:has(.DgYKBe:hover)) + .next{{background:red}}
        .prev:has(~ .KEVENd :hover) ~ .next{{color:blue}}</style>
        <div class=KYaZsb id=a><span class=wL7MCd id=x>x</span></div>
        <div class=KEVENd id=b><span class=DgYKBe id=y>y</span></div>
        <div class=next id=next></div><div id=other></div>
        <section id=deep><i class=prev></i>{}<i id=leaf></i>{}</section>",
        "<div class=KEVENd>".repeat(depth), "</div><i class=next></i>".repeat(depth)));
    let [a, x, b, y, next, other] = ["a", "x", "b", "y", "next", "other"].map(|id| by_id(&p, id));
    let f = crate::style_inval::HoverFilter::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!f.has_nonlocal_hover);
    for (node, expected) in [(other, vec![]), (x, vec![a]), (y, vec![b, next])] {
        let mut candidates = super::PseudoCandidates::default();
        assert!(super::collect_filter_candidates(&p.host.page.dom, &f, &[node], &mut candidates));
        assert_eq!(candidates.nodes, expected);
    }

    // Entering the nested branch changes the whole hover chain. Each matched anchor
    // and its next sibling share one slot apiece, including across filter collections.
    let dom = &p.host.page.dom;
    let (deep, leaf) = (by_id(&p, "deep"), by_id(&p, "leaf"));
    let chain: Vec<_> = std::iter::once(leaf).chain(dom.ancestors(leaf).take_while(|&n| n != deep)).collect();
    let expected: std::collections::HashSet<_> = dom.descendants(deep).filter(|&n| dom.get_attr(n, "class").is_some()).collect();
    assert_eq!(expected.len(), 2 * depth + 1);
    let mut candidates = super::PseudoCandidates::default();
    for _ in 0..2 {
        assert!(super::collect_filter_candidates(dom, &f, &chain, &mut candidates), "shared anchors exhausted the budget");
        assert_eq!(candidates.nodes.len(), expected.len(), "a candidate consumed more than one slot");
        assert_eq!(candidates.nodes.iter().copied().collect::<std::collections::HashSet<_>>(), expected);
    }

    // Keep both outer compounds hovered while toggling only their inner triggers.
    // This exercises anchor expansion even when the changed nodes have no direct keys.
    use makepad_web_dom::PseudoState;
    for (changed, enabled, a_red, next_red) in [
        ([a, b], true, false, true), ([x, y], true, true, false), ([x, y], false, false, true)
    ] {
        for node in changed {
            p.host.page.dom.set_pseudo_state_direct(node, PseudoState::HOVER, enabled);
        }
        assert!(super::try_fast_hover_update(&mut p.host, &changed));
        let patched = p.host.styles.elements.clone();
        let red = Color::rgb(255, 0, 0);
        assert_eq!(patched[&a].box_style.background_color == red, a_red);
        assert_eq!(patched[&next].box_style.background_color == red, next_red);
        p.host.dirty.style = true;
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(patched, p.host.styles.elements, "targeted hover agrees with full cascade");
    }
}

#[test]
fn shadow_internal_hover_does_not_block_light_dom_fast_hover() {
    for (shadow_rule, blocks_host) in [(".btn:hover{color:red}", false), (":host(:hover){color:red}", true)] {
        let html = format!("<style>a:hover{{color:red}}</style><a id=link href=#>link</a><div id=h></div>
            <script>document.getElementById('h').attachShadow({{mode:'open'}}).innerHTML =
            '<style>{shadow_rule}</style><button class=btn>x</button>';</script>");
        let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
        let (link, h) = (by_id(&p, "link"), by_id(&p, "h"));
        assert!(p.host.page.dom.shadow_root(h).is_some());
        assert!(!p.host.shadow.shadow_engines.is_empty());
        p.host.page.dom.set_pseudo_state_direct(link, makepad_web_dom::PseudoState::HOVER, true);
        assert!(super::try_fast_hover_update(&mut p.host, &[link]));
        assert_eq!(p.host.styles.elements[&link].inherited.color, Color::rgb(255, 0, 0));
        assert_eq!(super::try_fast_hover_update(&mut p.host, &[h]), !blocks_host);
    }
}

fn part_page(rules: &str) -> (PageSession, NodeId, NodeId) {
    let html = format!("<style>.a,.host{{padding:8px}} .light:hover{{color:blue}} {rules}</style>
        <div id=light class=light>light</div><div class=a id=outer><div class=host id=h></div></div>
        <div id=other></div><script>
        document.getElementById('h').attachShadow({{mode:'open'}}).innerHTML =
            '<div part=trk>track</div>';
        document.getElementById('other').attachShadow({{mode:'open'}});</script>");
    let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    let h = by_id(&p, "h");
    let dom = &p.host.page.dom;
    let part = dom.first_child(dom.shadow_root(h).expect("shadow root")).expect("part");
    (p, h, part)
}

fn hover_padding(p: &mut PageSession, node: NodeId) {
    let b = p.paint_tree().find(layout_id(node)).expect("padding box").border_box;
    let at = Point::new(b.x + 2., b.y + 2.);
    assert_eq!(p.deep_hit_test(at).map(|hit| hit.node), Some(node), "hover the element's own padding");
    hover(p, at);
}

fn check_part_against_full(p: &mut PageSession, part: NodeId) {
    let patched = p.host.styles.elements.clone();
    let red = Color::rgb(255, 0, 0);
    assert_eq!(patched[&part].inherited.color, red);
    let runs = runs_of(p, part);
    assert!(!runs.is_empty() && runs.iter().all(|t| t.color == red), "visible part text repainted");
    p.host.dirty.style = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(patched, p.host.styles.elements);
}

#[test]
fn part_hover_on_shadow_host_does_not_block_unrelated_light_dom_hover() {
    let (mut p, h, part) = part_page(".host:is(:hover,:active)::part(trk){color:red}
        .host::part(trk):focus{color:green}");
    let (light, other) = (by_id(&p, "light"), by_id(&p, "other"));
    let untouched = p.host.styles.elements[&part].inherited.clone();
    let at = center(&p, light);
    hover(&mut p, at);
    assert_eq!(p.host.styles.elements[&light].inherited.color, Color::rgb(0, 0, 255));
    assert!(Arc::ptr_eq(&untouched, &p.host.styles.elements[&part].inherited), "no full restyle");
    assert!(super::try_fast_hover_update(&mut p.host, &[other]), "unrelated shadow host");
    assert!(!super::try_fast_active_update(&mut p.host, &[h]), "host also tracks active");
    assert!(!super::try_fast_focus_update(&mut p.host, &[light], &[]), "part-state focus fallback");
    assert!(!super::try_fast_hover_update(&mut p.host, &[h]), "keyed shadow host");
    hover_padding(&mut p, h);
    check_part_against_full(&mut p, part);
}

#[test]
fn part_hover_on_part_state_or_with_outer_combinator_still_falls_back_soundly() {
    for (selector, hover_part) in [(".a:hover .host::part(trk)", false), (".host::part(trk):hover", true)] {
        let (mut p, _, part) = part_page(&format!("{selector}{{color:red}}"));
        let filters = super::ensure_filters(&mut p.host);
        assert!(filters.part_nonlocal[super::TrackedPseudo::Hover as usize], "{selector}");
        assert!(!filters.part_nonlocal[super::TrackedPseudo::Active as usize]);
        let outer = by_id(&p, "outer");
        assert!(!super::try_fast_hover_update(&mut p.host, &[outer]));
        if hover_part {
            let at = center(&p, part);
            hover(&mut p, at);
        } else {
            hover_padding(&mut p, outer);
        }
        check_part_against_full(&mut p, part);
    }
}

#[test]
fn child_has_hover_only_visits_the_changed_childs_parent_and_affected_sibling() {
    let mut p = page("<style>.anchor:has(> :is(.x:hover)) + aside{color:red}</style>
        <div class=anchor id=a><div id=x class=x><i id=deep></i></div></div><aside id=next></aside>");
    let [a, x, deep, next] = ["a", "x", "deep", "next"].map(|id| by_id(&p, id));
    let f = crate::style_inval::HoverFilter::build(&p.host.page.sheets, &p.host.shadow);
    for (changed, expected) in [(deep, vec![]), (x, vec![a, next])] {
        let mut candidates = super::PseudoCandidates::default();
        assert!(super::collect_filter_candidates(&p.host.page.dom, &f, &[changed], &mut candidates));
        assert_eq!(candidates.nodes, expected);
    }
    p.host.page.dom.set_pseudo_state_direct(x, makepad_web_dom::PseudoState::HOVER, true);
    assert!(super::try_fast_hover_update(&mut p.host, &[x]));
    let patched = p.host.styles.elements.clone();
    assert_eq!(patched[&next].inherited.color, Color::rgb(255, 0, 0));
    p.host.dirty.style = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(patched, p.host.styles.elements);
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

#[test]
fn fast_active_focus_and_focus_within_skip_full_restyle_and_layout() {
    let mut p = page("<!doctype html><style>\
        body{margin:0} .box{background:#eee;color:#111;padding:6px}\
        .box:focus-within{background:#def;box-shadow:0 2px 6px rgba(0,0,0,0.3)}\
        #b{color:#222;outline:0 solid transparent;background:#fff;border:1px solid #888}\
        #b:active{color:#c00}\
        #b:focus{color:#00c;outline:2px solid #00c}\
        </style><body><div id=wrap class=box><button id=b type=button>click me</button></div><p id=other>untouched</p></body>");
    let (wrap, b, other) = (by_id(&p, "wrap"), by_id(&p, "b"), by_id(&p, "other"));
    let layout_gen = p.host.paint_cache.layout_gen;
    let untouched = p.host.styles.elements[&other].inherited.clone();
    let pt = center(&p, b);

    // MouseDown activates `:active` and focuses `#b` (setting `:focus` + `:focus-within` on `#wrap`).
    p.handle_command(PageCommand::Input(WebInputEvent::MouseMove { x: pt.x, y: pt.y }), &mut FixedTextMeasurer);
    p.handle_command(PageCommand::Input(WebInputEvent::MouseDown { x: pt.x, y: pt.y, button: 0, clicks: 1 }), &mut FixedTextMeasurer);
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "mousedown :active+:focus+:focus-within skips full layout");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &untouched), "no full restyle on mousedown");
    assert_eq!(p.host.styles.elements[&wrap].box_style.background_color, Color::rgb(0xdd, 0xee, 0xff));
    assert_eq!(p.host.styles.elements[&b].box_style.outline_width, 2.0);
    assert_eq!(p.host.styles.elements[&b].inherited.color, Color::rgb(0x00, 0x00, 0xcc));

    // MouseUp releases `:active`, keeps `:focus` + `:focus-within`.
    p.handle_command(PageCommand::Input(WebInputEvent::MouseUp { x: pt.x, y: pt.y, button: 0 }), &mut FixedTextMeasurer);
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "mouseup skips full layout");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &untouched), "no full restyle on mouseup");
}

#[test]
fn set_focus_updates_pseudo_styles_before_blur_and_focus_callbacks() {
    let html = r#"<!doctype html><style>
        body { margin: 0; }
        .field { color: rgb(1, 2, 3); }
        .field:focus { color: rgb(4, 5, 6); }
        .wrap { background-color: rgb(10, 20, 30); }
        .wrap:focus-within { background-color: rgb(40, 50, 60); }
    </style><body><div id=w1 class=wrap><input id=a class=field></div><div id=w2 class=wrap><input id=b class=field></div><script>
        window.__log = [];
        const a = document.getElementById('a'), b = document.getElementById('b');
        const w1 = document.getElementById('w1'), w2 = document.getElementById('w2');
        a.addEventListener('blur', () => window.__log.push('blur:' + getComputedStyle(a).color + '|' + getComputedStyle(w1).backgroundColor));
        b.addEventListener('focus', () => window.__log.push('focus:' + getComputedStyle(b).color + '|' + getComputedStyle(w2).backgroundColor));
    </script></body>"#;
    let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    let (a, b) = (by_id(&p, "a"), by_id(&p, "b"));
    for target in [a, b] {
        let pt = center(&p, target);
        p.handle_command(PageCommand::Input(WebInputEvent::MouseMove { x: pt.x, y: pt.y }), &mut FixedTextMeasurer);
        p.handle_command(PageCommand::Input(WebInputEvent::MouseDown { x: pt.x, y: pt.y, button: 0, clicks: 1 }), &mut FixedTextMeasurer);
        p.handle_command(PageCommand::Input(WebInputEvent::MouseUp { x: pt.x, y: pt.y, button: 0 }), &mut FixedTextMeasurer);
    }
    let log = p.handle_command(PageCommand::EvalJs { id: 1, source: "window.__log.join(';')".into() }, &mut FixedTextMeasurer)
        .into_iter().find_map(|e| match e {
            crate::RuntimeEvent::Page(makepad_web_types::PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
            _ => None,
        }).expect("eval log");
    assert_eq!(
        log,
        "blur:rgb(1, 2, 3)|rgb(10, 20, 30);focus:rgb(4, 5, 6)|rgb(40, 50, 60)",
        "blur observes cleared :focus/:focus-within and focus observes applied :focus/:focus-within",
    );
}
