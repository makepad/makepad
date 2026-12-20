//! Incremental `:hover` restyles, and the page helpers other tests share.
#![forbid(unsafe_code)]

use super::TrackedPseudo;
use crate::tree_build::layout_id;
use crate::{PageSession, RuntimeConfig};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LineItem, TextFragment};
use makepad_web_types::{Color, FixedTextMeasurer, PageCommand, Point, Size, WebInputEvent};
use std::sync::Arc;

pub(crate) fn page(html: &str) -> PageSession {
    // Freeze time before loading too, so layout cannot consume an animation's first ticks.
    let config = RuntimeConfig { enable_js: false, deterministic_clock: true, ..RuntimeConfig::default() };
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
        let mut candidates = super::PseudoCandidates::new(&p.host);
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
    let mut candidates = super::PseudoCandidates::new(&p.host);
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
        assert_eq!(patched[&a].box_style.paint.background_color == red, a_red);
        assert_eq!(patched[&next].box_style.paint.background_color == red, next_red);
        p.host.dirty.style = true;
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(patched, p.host.styles.elements, "targeted hover agrees with full cascade");
    }
}

#[test]
fn hover_rules_of_a_shadow_tree_restyle_its_host_and_leave_other_elements_the_fast_path() {
    for (shadow_rule, reads_host) in [(".btn:hover{color:red}", false), (":host(:hover){color:red}", true)] {
        let html = format!("<style>a:hover{{color:red}}</style><a id=link href=#>link</a><div id=h></div>
            <script>document.getElementById('h').attachShadow({{mode:'open'}}).innerHTML =
            '<style>{shadow_rule}</style><button class=btn>x</button>';</script>");
        let mut p = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
        p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
        let (link, h) = (by_id(&p, "link"), by_id(&p, "h"));
        assert!(p.host.page.dom.shadow_root(h).is_some());
        assert!(p.host.shadow.shadow_engines.values().next().is_some());
        p.host.page.dom.set_pseudo_state_direct(link, makepad_web_dom::PseudoState::HOVER, true);
        assert!(super::try_fast_hover_update(&mut p.host, &[link]));
        assert_eq!(p.host.styles.elements[&link].inherited.color, Color::rgb(255, 0, 0));
        p.host.page.dom.set_pseudo_state_direct(h, makepad_web_dom::PseudoState::HOVER, true);
        assert!(super::try_fast_hover_update(&mut p.host, &[h]));
        assert_eq!(p.host.styles.elements[&h].inherited.color == Color::rgb(255, 0, 0), reads_host);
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
    assert!(!super::try_fast_update(&mut p.host, TrackedPseudo::Focus, &[light]), "part-state focus fallback");
    let full_restyles = p.host.page.full_restyles;
    hover_padding(&mut p, h);
    assert_eq!(p.host.page.full_restyles, full_restyles, "the host restyles with its tree");
    check_part_against_full(&mut p, part);
}

#[test]
fn part_hover_on_part_state_or_with_outer_combinator_still_falls_back_soundly() {
    for (selector, hover_part) in [(".a:hover .host::part(trk)", false), (".host::part(trk):hover", true)] {
        let (mut p, _, part) = part_page(&format!("{selector}{{color:red}}"));
        let filters = super::ensure_filters(&mut p.host);
        assert!(filters.part_nonlocal[TrackedPseudo::Hover as usize], "{selector}");
        assert!(!filters.part_nonlocal[TrackedPseudo::Active as usize]);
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
        let mut candidates = super::PseudoCandidates::new(&p.host);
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
fn inline_link_hover_patches_nested_fragments_and_hidden_descendants() {
    // An inline box may be a direct child of the root paint box when its
    // parent is display:contents. Only the body can propagate to the canvas.
    for body in ["", "display:contents"] {
        let html = format!("<!doctype html><style>body{{{body}}} a{{padding:0 3px;color:blue;text-decoration:none}}
            a:hover{{text-decoration:underline;color:red;background-color:yellow}}</style>
            <a href='#' id=a>one <b>two <span style='color:green'>three</span></b>
            <i style='display:none'>hidden</i> four five six seven eight nine ten eleven twelve</a>");
        let (mut fast, mut full) = (page(&html), page(&html));
        let link = by_id(&fast, "a");
        let generation = fast.host.paint_cache.layout_gen;
        let mut dispatch_false = 0;
        for on in [true, false] {
            set_hover(&mut fast, &[link], on);
            set_hover(&mut full, &[link], on);
            dispatch_false += usize::from(!super::try_fast_hover_update(&mut fast.host, &[link]));
            assert_eq!(dispatch_false, 0);
            assert!(!fast.host.dirty.style && !fast.host.dirty.layout_pending());
            full.host.dirty.style = true;
            full.host.flush_layout(&mut FixedTextMeasurer);
            assert_eq!(fast.host.styles.elements, full.host.styles.elements);
            assert_eq!(fast.paint_tree().nodes.len(), full.paint_tree().nodes.len());
            for (patched, fresh) in fast.paint_tree().nodes.iter().zip(&full.paint_tree().nodes) {
                assert_eq!(patched, fresh);
            }
            fast.host.build_frame_display_list();
            full.host.build_frame_display_list();
            assert_eq!(fast.display_list().unwrap(), full.display_list().unwrap());
            assert_eq!(generation, fast.host.paint_cache.layout_gen);
        }
    }
}

#[test]
fn dropdown_restyles_use_the_engine_inline_cache_and_scale_with_document_size() {
    for (count, untouched) in [(400, 0), (400, 600), (550, 600)] {
        let mut p = page(&format!("<div id=menu>{}</div>{}", "<div></div>".repeat(count), "<p></p>".repeat(untouched)));
        let menu = by_id(&p, "menu");
        let rows: Vec<_> = p.host.page.dom.children(menu).collect();
        let text = "background-color:rgb(17,34,51)";
        for &row in &rows {
            p.host.page.dom.set_attr(row, "style", text);
        }
        let restyles = p.host.page.full_restyles;
        let generation = p.host.paint_cache.layout_gen;
        p.host.sub.devtools.frame_accum.style_dirty_count = 0;
        p.host.flush_layout(&mut FixedTextMeasurer);
        assert_eq!(p.host.page.full_restyles, restyles);
        assert_eq!(p.host.paint_cache.layout_gen, generation);
        assert_eq!(p.host.sub.devtools.frame_accum.style_dirty_count, count as u32);
        assert!(p.host.engine.inline_cache().lock().unwrap().get(text).0.is_some());
        assert!(rows.iter().all(|n| p.host.styles.elements[n].box_style.paint.background_color == Color::rgb(17, 34, 51)));
    }
}

/// A hover that underlines a block's text with its own thickness and offset (a result title in a
/// grid column, which a local layout may not redo) repaints the text runs in place, as a full
/// restyle and layout draw them, and the unhover restores them.
#[test]
fn hover_underline_thickness_and_offset_repaint_in_place() {
    let html = "<style>body{margin:0} main{display:grid} .r:hover{text-decoration-line:underline;text-decoration-thickness:2px;text-underline-offset:3px}</style>\
        <main><div id=r class=r>Result title</div><p id=other>other</p></main>";
    let (mut fast, mut full) = (page(html), page(html));
    let r = by_id(&fast, "r");
    let deco = |p: &PageSession| runs_of(p, r).into_iter().map(|t| t.decoration).collect::<Vec<_>>();
    let plain = deco(&fast);
    for on in [true, false] {
        set_hover(&mut fast, &[r], on);
        assert!(super::try_fast_hover_update(&mut fast.host, &[r]), "the fast path takes it");
        assert!(!fast.host.dirty.style && !fast.host.dirty.layout && fast.host.dirty.local_layout_roots.is_empty(), "a paint patch, no layout");
        set_hover(&mut full, &[r], on);
        full.host.dirty.style = true;
        for p in [&mut fast, &mut full] {
            p.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
        }
        let shown = deco(&fast);
        assert!(!shown.is_empty() && shown.iter().all(|d| d.underline == on), "{shown:?}");
        if on {
            assert!(shown.iter().all(|d| d.thickness == Some(2.) && d.underline_offset == Some(3.)), "{shown:?}");
        } else {
            assert_eq!(shown, plain, "the unhover restores");
        }
        assert_eq!(shown, deco(&full), "as a full restyle and layout draw it");
        assert_shows_the_same(&fast, &full, if on { "hover" } else { "unhover" });
    }
}

#[test]
fn fast_hover_patches_sibling_target_incrementally() {
    let mut p = page("<style>.cb:hover + .lbl{background-color:yellow}</style>\
        <body style='margin:0'><div id=cb class=cb style='height:20px'>cb</div><div id=lbl class=lbl style='height:20px'>lbl</div>\
        <div id=other style='height:20px'>other</div></body>");
    let (cb, lbl, other) = (by_id(&p, "cb"), by_id(&p, "lbl"), by_id(&p, "other"));
    let layout_gen = p.host.paint_cache.layout_gen;
    let untouched = p.host.styles.elements[&other].inherited.clone();
    let bg = |p: &PageSession| p.paint_tree().find(layout_id(lbl)).expect("label").style.box_style.paint.background_color;
    assert_ne!(bg(&p), Color::rgb(255, 255, 0));
    let at = center(&p, cb);
    hover(&mut p, at);
    assert_eq!(bg(&p), Color::rgb(255, 255, 0), "the `+` target repaints");
    assert_eq!(p.host.styles.elements[&lbl].box_style.paint.background_color, Color::rgb(255, 255, 0));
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
    assert_eq!(p.host.styles.elements[&wrap].box_style.paint.background_color, Color::rgb(0xdd, 0xee, 0xff));
    assert_eq!(p.host.styles.elements[&b].box_style.paint.outline_width, 2.0);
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

fn box_rects(p: &PageSession, nodes: &[NodeId]) -> Vec<makepad_web_types::Rect> {
    nodes.iter().map(|&n| p.paint_tree().find(layout_id(n)).expect("a box").border_box).collect()
}

fn set_hover(p: &mut PageSession, nodes: &[NodeId], on: bool) {
    for &n in nodes {
        p.host.page.dom.set_pseudo_state_direct(n, makepad_web_dom::PseudoState::HOVER, on);
    }
}

#[test]
fn hover_that_changes_geometry_stashes_local_layout_roots_without_a_full_restyle() {
    let mut p = page("<style>body{margin:0} .a{height:60px;overflow:hidden} .a:hover .b{padding:4px}</style>\
        <div id=a class=a><div id=b class=b>b</div></div><div id=other>other</div>\
        <div id=d class=a><div id=e class=b>e</div></div>");
    let [a, b, other, d, e] = ["a", "b", "other", "d", "e"].map(|id| by_id(&p, id));
    let all = [a, b, other, d, e];
    let rest = p.host.styles.elements[&other].inherited.clone();
    let initial = box_rects(&p, &all);

    set_hover(&mut p, &[a], true);
    assert!(super::try_fast_hover_update(&mut p.host, &[a]));
    assert!(!p.host.dirty.style, "no full restyle");
    assert_eq!(p.host.dirty.local_layout_roots, vec![b], "the padded element is laid out alone");

    // With a layout pending, the next hover waits for it instead of restyling now.
    set_hover(&mut p, &[d], true);
    assert!(super::try_fast_hover_update(&mut p.host, &[d]));
    assert!(!p.host.dirty.style);
    assert_eq!(p.host.dirty.pseudo_nodes, vec![d], "queued behind the pending layout");
    assert_eq!(p.host.dirty.local_layout_roots, vec![b]);

    p.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    assert!(p.host.dirty.local_layout_roots.is_empty() && p.host.dirty.pseudo_nodes.is_empty());
    let hovered = box_rects(&p, &all);
    for (i, n) in [(1, "b"), (4, "e")] {
        assert_eq!(hovered[i].height, initial[i].height + 8., "{n} gained 4px padding on both sides");
    }
    assert_eq!(hovered[2], initial[2], "the fixed-height parents keep the rest in place");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &rest), "no full restyle");
    let patched = p.host.styles.elements.clone();
    p.host.dirty.style = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(patched, p.host.styles.elements, "targeted hover agrees with full cascade");
    assert_eq!(hovered, box_rects(&p, &all), "local layout agrees with full layout");

    set_hover(&mut p, &[a, d], false);
    assert!(super::try_fast_hover_update(&mut p.host, &[a, d]));
    assert!(!p.host.dirty.style && !p.host.dirty.local_layout_roots.is_empty());
    p.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(box_rects(&p, &all), initial, "leaving restores the geometry");
}

/// A hovered result with an inline `<svg>` icon restyles the icon in place: the styles inside
/// the `<svg>` commit as a full cascade would give them and only the icon's picture is
/// rebuilt, under its handle, with no full restyle or layout.
#[test]
fn hover_over_inline_svg_rebuilds_only_its_picture() {
    let mut p = page("<style>body{margin:0} .q{color:#00f;height:20px} .q:hover{color:#f00} .q:hover path{opacity:.5}</style>\
        <div id=q class=q><svg id=icon width=10 height=10><path id=dot d='M0 0h10v10z' fill=currentColor /></svg> More</div>\
        <p id=other>other</p>");
    let [q, icon, dot, other] = ["q", "icon", "dot", "other"].map(|id| by_id(&p, id));
    let layout_gen = p.host.paint_cache.layout_gen;
    let untouched = p.host.styles.elements[&other].inherited.clone();
    let (handle, source) = (p.host.page.pictures.svgs[&icon].0, p.host.page.svg_sources[&icon].clone());
    set_hover(&mut p, &[q], true);
    assert!(super::try_fast_hover_update(&mut p.host, &[q]), "the icon keeps the fast path");
    assert!(!p.host.dirty.style && p.host.dirty.local_layout_roots.is_empty(), "paint only");
    assert_eq!(p.host.styles.elements[&dot].inherited.color, Color::rgb(255, 0, 0));
    assert_ne!(p.host.page.svg_sources[&icon], source, "the icon's source is rebuilt");
    assert_eq!(p.host.page.pictures.svgs[&icon].0, handle, "under its handle");
    p.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(p.host.paint_cache.layout_gen, layout_gen, "no full layout");
    assert!(Arc::ptr_eq(&p.host.styles.elements[&other].inherited, &untouched), "no full restyle");
    let (patched, drawn) = (p.host.styles.elements.clone(), p.host.page.svg_sources[&icon].clone());
    p.host.dirty.style = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(patched, p.host.styles.elements, "targeted hover agrees with the full cascade");
    assert_eq!(drawn, p.host.page.svg_sources[&icon], "and draws the icon as it does");
}

#[test]
fn real_world_hover_selector_shapes_key_to_their_candidates() {
    let mut p = page("<style>
        .card:hover:not(:has(.badge:hover)) .title{color:#f00}
        :is(button,a,[role=button]):is(:hover,:focus-visible) .ic{color:#00f}
        .row:hover+.nx{background:#ff0}
        .lead:hover~.tail:before{content:'x';color:#0f0}
        </style>
        <div class=card id=kt><div class=badge id=lz>z</div><span class=title id=pc>p</span></div>
        <button id=btn><i class=ic id=ic>i</i></button>
        <div class=row id=pm>m</div><div class=nx id=nx>n</div>
        <div class=lead id=lg>l</div><div class=tail id=oy>t</div><div id=other>o</div>");
    let [kt, lz, btn, ic, pm, nx, lg, oy, other] = ["kt", "lz", "btn", "ic", "pm", "nx", "lg", "oy", "other"].map(|id| by_id(&p, id));
    let f = crate::style_inval::HoverFilter::build(&p.host.page.sheets, &p.host.shadow);
    assert!(!f.has_nonlocal_hover);
    assert!(!f.self_keys.match_all && !f.next_sibling_keys.match_all && !f.subseq_sibling_keys.match_all);
    // `:has()` anchors by their compound, tag/attribute `:is()` lists, `+`/`~` targets
    // (a `::before` target restyles through its owner), the unmatched hovers nothing.
    // The last column: the hover changes a style (`lz` inside `kt` cancels the `:not(:has())` rule).
    let cases = [
        (vec![other], vec![], false),
        (vec![lz, kt], vec![kt], false),
        (vec![kt], vec![kt], true),
        (vec![ic, btn], vec![btn], true),
        (vec![pm], vec![pm, nx], true),
        (vec![lg], vec![lg, oy, other], true),
    ];
    for (changed, expected, _) in &cases {
        let mut candidates = super::PseudoCandidates::new(&p.host);
        assert!(super::collect_filter_candidates(&p.host.page.dom, &f, changed, &mut candidates));
        assert_eq!(&candidates.nodes, expected);
    }
    // A changed `::before` box is left to the full restyle, so that shape is checked by candidates alone.
    for (changed, _, restyles) in cases.iter().filter(|(c, ..)| !c.contains(&lg)) {
        let counted = |p: &PageSession| p.host.sub.devtools.frame_accum.style_dirty_count;
        for on in [true, false] {
            let before = counted(&p);
            set_hover(&mut p, changed, on);
            assert!(super::try_fast_hover_update(&mut p.host, changed), "{changed:?} {on}");
            assert!(!p.host.dirty.style, "{changed:?} {on}");
            assert_eq!(counted(&p) != before, *restyles, "work only for hovers that change a style");
            let patched = p.host.styles.elements.clone();
            p.host.dirty.style = true;
            p.host.flush_layout(&mut FixedTextMeasurer);
            assert_eq!(patched, p.host.styles.elements, "targeted hover agrees with full cascade");
        }
    }
}

#[test]
fn has_anchor_without_a_key_keeps_the_exact_fallback() {
    // Any ancestor could be the `:has()` anchor, so a hovered descendant cannot be keyed to one.
    let mut p = page("<style>:not(:has(.b:hover)) .c{color:red}</style><div class=b id=x></div><div class=c id=c></div>");
    let (x, c) = (by_id(&p, "x"), by_id(&p, "c"));
    let f = crate::style_inval::HoverFilter::build(&p.host.page.sheets, &p.host.shadow);
    assert!(f.has_nonlocal_hover);
    assert!(!super::try_fast_hover_update(&mut p.host, &[x]));
    assert!(!super::try_fast_hover_update(&mut p.host, &[c]));
}

#[test]
fn hover_that_changes_text_width_splices_in_place_like_a_full_layout() {
    let mut p = page("<style>body{margin:0} #intro{color:#123456} .t:hover{font-weight:bold}</style>\
        <p id=intro>Intro text</p><ul><li id=i1><a id=a1 class=t href=#s1>One</a></li>\
        <li id=i2><a id=a2 class=t href=#s2>Two two</a></li></ul><p id=after>After text</p>");
    let [intro, a1, a2] = ["intro", "a1", "a2"].map(|id| by_id(&p, id));
    let all = [intro, a1, a2, by_id(&p, "after")];
    let weight = |p: &PageSession, n: NodeId| {
        let tree = p.paint_tree();
        runs_of(p, n).iter().map(|t| tree.font_table[t.font_id as usize].weight).collect::<Vec<_>>()
    };
    let rest = p.host.styles.elements[&intro].inherited.clone();
    let rest_box = p.paint_tree().find(layout_id(intro)).expect("a box").style.clone();
    assert_eq!(weight(&p, a1), vec![400]);
    set_hover(&mut p, &[a1], true);
    assert!(super::try_fast_hover_update(&mut p.host, &[a1]));
    assert!(!p.host.dirty.style && !p.host.dirty.local_layout_roots.is_empty());
    p.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(weight(&p, a1), vec![700]);
    assert!(Arc::ptr_eq(&p.host.styles.elements[&intro].inherited, &rest), "no full restyle");
    assert!(Arc::ptr_eq(&p.paint_tree().find(layout_id(intro)).expect("a box").style, &rest_box), "no full layout");
    let (patched, rects) = (p.host.styles.elements.clone(), box_rects(&p, &all));
    p.host.dirty.style = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    assert_eq!(patched, p.host.styles.elements, "targeted hover agrees with full cascade");
    assert_eq!(rects, box_rects(&p, &all), "local layout agrees with full layout");
    assert_eq!(weight(&p, a2), vec![400]);
}

#[test]
fn hovering_the_parent_of_an_inheriting_keyframe_restyles_the_keyframe() {
    // The child's keyframe takes its width from the parent the hover widens.
    let mut p = page("<!doctype html><style>body{margin:0} #p{width:100px;height:40px} #p:hover{width:200px}
        @keyframes grow { from, to {width:inherit} } #c{width:50px;height:10px;animation:grow 10s linear infinite}
        </style><div id=p><div id=c></div></div>");
    let child = layout_id(by_id(&p, "c"));
    assert_eq!(p.paint_tree().find(child).unwrap().border_box.width, 100.);
    let at = center(&p, by_id(&p, "p"));
    hover(&mut p, at);
    p.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
    assert_eq!(p.paint_tree().find(child).unwrap().border_box.width, 200., "the keyframe inherits the hovered width");
}

/// That `fast` shows and runs what `full` does: each element's shown style (the properties that
/// differ, named) and box, and the transitions under way (element, property, start on the page's
/// clock in µs, duration).
fn assert_shows_the_same(fast: &PageSession, full: &PageSession, what: &str) {
    let dom = &full.host.page.dom;
    for n in dom.descendants(full.host.page.doc) {
        let (a, b) = (fast.host.styles.elements.get(&n), full.host.styles.elements.get(&n));
        if a != b {
            let mut props = Vec::new();
            if let (Some(a), Some(b)) = (a, b) {
                crate::anim_extra::each_transition_prop(|p| if crate::anim_extra::prop_differs_any(p, a, b) { props.push(p.name()) });
            }
            panic!("{what}: {n:?} <{}> shows {props:?} otherwise", dom.element_data(n).map_or("", |d| d.tag.as_str()));
        }
        let rect = |p: &PageSession| p.paint_tree().find(layout_id(n)).map(|b| b.border_box);
        assert_eq!(rect(fast), rect(full), "{what}: the box of {n:?}");
    }
    let runs = |p: &PageSession| {
        let now = p.host.clock.anim_now();
        let mut runs: Vec<_> = p.host.animations.transitions.iter().map(|t| (t.node, t.name().to_owned(), ((t.start - now) * 1e3).round() as i64, t.duration)).collect();
        runs.sort_by(|a, b| (a.0 .0, &a.1).cmp(&(b.0 .0, &b.1)));
        runs
    };
    assert_eq!(runs(fast), runs(full), "{what}: the transitions");
}

/// A hover that lays out elements declaring transitions (with a keyframe animation running
/// elsewhere) restyles and lays out only the hovered subtree, starts the transitions of paint and
/// layout properties a full restyle starts (an inherited colour's too, around a child that lays
/// out), and shows and runs at every step what a full restyle and layout of the same page do.
#[test]
fn hover_that_lays_out_transitioning_elements_matches_a_full_restyle() {
    let html = "<style>body{margin:0} #intro{color:#123456} @keyframes pulse{to{opacity:.5}} #spin{animation:pulse 1s linear infinite}
        .t{color:#00f;transition:color 100ms linear} .t:hover{color:#f00;font-weight:bold} .q{transition:opacity .3s} .q:hover{font-weight:bold}
        .w{width:100px;height:20px;transition:width 100ms linear} .w:hover{width:200px}
        .c{color:#00f;transition:color 100ms linear} .c:hover{color:#f00} .cb:hover{font-weight:bold}</style>
        <p id=intro>Intro text</p><div id=spin>spin</div><ul><li><a id=t class=t href=#s1>One</a></li><li><a id=q class=q href=#s2>Two two</a></li></ul>
        <div id=w class=w>wide</div><div id=c class=c>Some <span id=cb class=cb>child text</span></div><p id=after>After text</p>";
    // (the hover chain, innermost last; the transitions it starts)
    for (chain, starts) in [(&["t"][..], 1), (&["q"], 0), (&["w"], 1), (&["c", "cb"], 1)] {
        let hovered = chain.join(">");
        let (mut fast, mut full) = (page(html), page(html));
        // Each page's clock stopped at its own load: run the keyframes of both in one phase.
        let (fast_now, full_now) = (fast.host.clock.anim_now(), full.host.clock.anim_now());
        for (b, a) in full.host.animations.animations.iter_mut().zip(&fast.host.animations.animations) {
            b.start = full_now - (fast_now - a.start);
        }
        full.host.animations.force_resample();
        full.advance_time(std::time::Duration::ZERO, true, &mut FixedTextMeasurer);
        let (nodes, intro) = (chain.iter().map(|id| by_id(&fast, id)).collect::<Vec<_>>(), by_id(&fast, "intro"));
        let untouched = fast.host.styles.elements[&intro].inherited.clone();
        let intro_box = fast.paint_tree().find(layout_id(intro)).expect("a box").style.clone();
        set_hover(&mut fast, &nodes, true);
        assert!(super::try_fast_hover_update(&mut fast.host, &nodes), "{hovered}: the fast path takes it");
        assert!(!fast.host.dirty.style && !fast.host.dirty.layout && !fast.host.dirty.local_layout_roots.is_empty(), "{hovered}: a local layout");
        assert_eq!(fast.host.animations.transitions.len(), starts, "{hovered}: the transitions it starts");
        set_hover(&mut full, &nodes, true);
        full.host.dirty.style = true;
        for (step, ms) in [0, 40, 70, 200].into_iter().enumerate() {
            for p in [&mut fast, &mut full] {
                p.advance_time(std::time::Duration::from_millis(ms), true, &mut FixedTextMeasurer);
            }
            if step == 0 {
                assert!(Arc::ptr_eq(&fast.host.styles.elements[&intro].inherited, &untouched), "{hovered}: no full restyle");
                assert!(Arc::ptr_eq(&fast.paint_tree().find(layout_id(intro)).expect("a box").style, &intro_box), "{hovered}: laid out in place");
            }
            assert_shows_the_same(&fast, &full, &format!("{hovered} +{ms} ms"));
        }
        assert!(fast.host.animations.transitions.is_empty(), "{hovered}: the transitions ended");
    }
}
