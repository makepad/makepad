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

/// Compares every live `LayoutNodeId`'s border/content/overflow boxes, live-ID set,
/// `parent < child` slot ordering invariant, and `content_size` against a fresh full
/// restyle + layout of the same DOM.
fn assert_live_geometry_matches_full_layout(p: &mut PageSession, what: &str) {
    let collect = |tree: &makepad_web_layout::PaintableTree| {
        let mut map = std::collections::HashMap::new();
        let mut stack = vec![0usize];
        while let Some(i) = stack.pop() {
            let n = &tree.nodes[i];
            for &ch in &n.children {
                assert!(i < ch, "{what}: PaintableTree ordering violated: parent {i} >= child {ch}");
            }
            if let Some(id) = n.id.filter(|id| id.0 < crate::tree_build::PSEUDO_ID_BASE) {
                map.insert(id, (n.border_box, n.content_box, n.overflow_rect));
            }
            stack.extend_from_slice(&n.children);
        }
        map
    };
    let spliced_live = collect(p.paint_tree());
    let spliced_content_size = p.paint_tree().content_size;
    p.host.dirty.style = true;
    p.host.dirty.layout = true;
    p.host.flush_layout(&mut FixedTextMeasurer);
    let tree = p.paint_tree();
    let full_live = collect(tree);
    assert_eq!(spliced_live.len(), full_live.len(), "{what}: live-ID count mismatch");
    for (id, (bb, cb, ov)) in spliced_live {
        let &(fbb, fcb, fov) = full_live.get(&id).expect("live id present in full layout");
        let eq = |a: makepad_web_types::Rect, b: makepad_web_types::Rect| {
            (a.x - b.x).abs() < 0.05 && (a.y - b.y).abs() < 0.05
                && (a.width - b.width).abs() < 0.05 && (a.height - b.height).abs() < 0.05
        };
        assert!(eq(bb, fbb), "{what}: border_box mismatch for {id:?}: spliced={bb:?} full={fbb:?}");
        assert!(eq(cb, fcb), "{what}: content_box mismatch for {id:?}: spliced={cb:?} full={fcb:?}");
        assert!(eq(ov, fov), "{what}: overflow_rect mismatch for {id:?}: spliced={ov:?} full={fov:?}");
    }
    assert!((spliced_content_size.width - tree.content_size.width).abs() < 0.1,
        "{what}: content_size.width spliced={} full={}", spliced_content_size.width, tree.content_size.width);
    assert!((spliced_content_size.height - tree.content_size.height).abs() < 0.1,
        "{what}: content_size.height spliced={} full={}", spliced_content_size.height, tree.content_size.height);
}

#[test]
fn textarea_focus_and_typing_in_flex_row_uses_local_relayout() {
    let html = "<!doctype html><style>body{margin:0}.bar{display:flex;width:400px;padding:6px}\
        textarea{flex:1;height:28px;border:none;font-size:14px}</style>\
        <body><div class=bar><textarea id=q>hi</textarea><button id=btn>Go</button></div><p id=other>other</p></body>";
    let mut p = PageSession::new(Size::new(500., 300.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (q, other) = (by_id(&p, "q"), by_id(&p, "other"));
    let witness = Witness::of(&p, other);
    let pt = crate::hover_fast::tests::center(&p, q);
    for ev in [
        makepad_web_types::WebInputEvent::MouseMove { x: pt.x, y: pt.y },
        makepad_web_types::WebInputEvent::MouseDown { x: pt.x, y: pt.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt.x, y: pt.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: " there".into() },
    ] {
        p.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!witness.restyled(&p), "textarea focus + typing skips full restyle");
    assert!(!witness.relaid_out(&p), "textarea focus + typing in flex-row skips full layout");
    assert_live_geometry_matches_full_layout(&mut p, "textarea local relayout");
}

#[test]
fn structural_dropdown_append_and_vertical_shift_matches_full_layout_with_zero_full_passes() {
    // Models Google SERP's search dropdown: 120 results, `:has()` rules, inline SVGs,
    // `aria-*` updates, and a loop appending rows + reading `offsetHeight`.
    let mut body = String::from("<header style='padding:12px;border-bottom:1px solid #ddd'>\
        <div id=sbar style='display:flex;width:400px'><textarea id=q style='flex:1;height:28px'>rust</textarea></div>\
        <div id=dd style='display:none;width:400px;border:1px solid #ccc'></div></header><main id=main>");
    for i in 0..120 {
        body.push_str(&format!("<article id=r{i}><svg width='16' height='16' viewBox='0 0 24 24'><path d='M0 0h24v24z'/></svg><p>Result {i}</p></article>"));
    }
    body.push_str("</main><script>const q=document.getElementById('q'),dd=document.getElementById('dd');\
        q.addEventListener('click',()=>{q.setAttribute('aria-expanded','true');dd.style.display='block';dd.innerHTML='';\
        window.__hs=[];for(let i=0;i<6;i++){const row=document.createElement('div');row.className='row';\
        row.innerHTML='<svg width=\"16\" height=\"16\" viewBox=\"0 0 24 24\"><path d=\"M1 1l8 8\"/></svg><span>item '+i+'</span>';\
        dd.appendChild(row);window.__hs.push(row.offsetHeight);}});</script>");
    let html = format!("<!doctype html><style>body{{margin:0;font-size:20px}}.x:has(.y){{color:red}}.row{{padding:4px}}svg{{fill:currentColor}}</style><body>{body}</body>");
    let mut p = PageSession::new(Size::new(600., 800.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html }, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);

    let (q, main, r119) = (by_id(&p, "q"), by_id(&p, "main"), by_id(&p, "r119"));
    let main_y_before = p.paint_tree().find(layout_id(main)).expect("main").border_box.y;
    let witness = Witness::of(&p, r119);
    let pt = crate::hover_fast::tests::center(&p, q);
    for ev in [
        makepad_web_types::WebInputEvent::MouseMove { x: pt.x, y: pt.y },
        makepad_web_types::WebInputEvent::MouseDown { x: pt.x, y: pt.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt.x, y: pt.y, button: 0 },
    ] {
        p.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let main_y_after = p.paint_tree().find(layout_id(main)).expect("main").border_box.y;
    assert!(main_y_after > main_y_before + 80.0, "dropdown growth pushed <main> down: {main_y_before} -> {main_y_after}");
    assert!(!witness.restyled(&p), "SERP dropdown append + aria-* caused 0 full restyles");
    assert!(!witness.relaid_out(&p), "SERP dropdown append + vertical shift caused 0 full layouts");
    assert_live_geometry_matches_full_layout(&mut p, "SERP dropdown vertical shift");
}

#[test]
fn abspos_dropdown_mutation_matches_full_layout_without_full_restyle_or_layout() {
    let html = "<!doctype html><style>body{margin:0}#host{position:relative;width:400px;height:40px}\
        #pop{position:absolute;top:40px;left:0;width:400px;border:1px solid #999}</style>\
        <body><div id=host><div id=pop><p>one</p></div></div><p id=below>below</p></body>";
    let mut p = PageSession::new(Size::new(500., 400.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (below, pop) = (by_id(&p, "below"), by_id(&p, "pop"));
    let below_y = p.paint_tree().find(layout_id(below)).expect("below").border_box.y;
    let witness = Witness::of(&p, below);
    p.handle_command(PageCommand::EvalJs {
        id: 1,
        source: "const pop=document.getElementById('pop');for(let i=0;i<4;i++){const d=document.createElement('div');d.textContent='row '+i;pop.appendChild(d);} pop.offsetHeight".into(),
    }, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p.paint_tree().find(layout_id(below)).expect("below").border_box.y, below_y, "abspos popup does not move normal flow");
    assert!(p.paint_tree().find(layout_id(pop)).expect("pop").border_box.height > 60.0);
    assert!(!witness.restyled(&p), "abspos popup append skips full restyle");
    assert!(!witness.relaid_out(&p), "abspos popup append skips full layout");
    assert_live_geometry_matches_full_layout(&mut p, "abspos popup");
}

#[test]
fn fast_simple_query_selector_matches_full_parser_semantics() {
    let html = "<!doctype html><body><div id=a class='foo bar'><span class=bar></span>\
        <svg viewBox='0 0 10 10'><linearGradient id=lg></linearGradient></svg></div></body>";
    let mut p = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    let out = p.handle_command(PageCommand::EvalJs {
        id: 1,
        source: "[document.querySelector('#a')?.id, document.querySelectorAll('.bar').length, \
            document.querySelector('DIV')?.id, document.querySelector('linearGradient')?.id, \
            document.querySelector('lineargradient') === null, document.querySelector('span').closest('.foo')?.id, \
            document.querySelector('span').matches('.bar'), document.querySelector('.bar\\u00A0') === null].join(',')".into(),
    }, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        crate::RuntimeEvent::Page(makepad_web_types::PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
        _ => None,
    }).expect("eval");
    assert_eq!(out, "a,2,a,lg,true,a,true,true");
}

#[test]
fn audit_regression_textarea_resize_flex_shrink_scroller_shadow_movebefore_and_zindex() {
    let eval = |p: &mut PageSession, src: &str| -> String {
        p.handle_command(PageCommand::EvalJs { id: 1, source: src.into() }, &mut FixedTextMeasurer)
            .into_iter().find_map(|e| match e {
                crate::RuntimeEvent::Page(makepad_web_types::PageEvent::EvalResult { ok: true, value, .. }) => Some(value),
                _ => None,
            }).expect("eval ok")
    };
    // 1. Textarea size change on `:focus` and inline `style.height` must update painted box.
    let html1 = "<!doctype html><style>body{margin:0}textarea{box-sizing:border-box;width:120px;height:30px}textarea:focus{width:240px}</style>\
        <body><textarea id=q>hi</textarea></body>";
    let mut p = PageSession::new(Size::new(500., 300.), RuntimeConfig::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html1.into() }, &mut FixedTextMeasurer);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let q = by_id(&p, "q");
    assert!((p.paint_tree().find(layout_id(q)).unwrap().border_box.width - 120.0).abs() < 5.0);
    assert_eq!(eval(&mut p, "var q=document.getElementById('q');q.focus();Math.round(q.getBoundingClientRect().width)"), "240");
    assert_eq!(eval(&mut p, "q.style.height='90px';Math.round(q.getBoundingClientRect().height)"), "90");
    assert_live_geometry_matches_full_layout(&mut p, "textarea resize");

    // 2. Flex row auto-width item shortening text must shrink and shift sibling left.
    let html2 = "<!doctype html><style>body{margin:0}.row{display:flex}#a{overflow:hidden;white-space:nowrap}</style>\
        <body><div class=row><div id=a>FollowingAll</div><div id=b>Next</div></div></body>";
    let mut p2 = PageSession::new(Size::new(500., 200.), RuntimeConfig::default());
    p2.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html2.into() }, &mut FixedTextMeasurer);
    p2.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let bx_before = p2.paint_tree().find(layout_id(by_id(&p2, "b"))).unwrap().border_box.x;
    eval(&mut p2, "document.getElementById('a').textContent='Go'; document.getElementById('b').offsetLeft");
    p2.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let bx_after = p2.paint_tree().find(layout_id(by_id(&p2, "b"))).unwrap().border_box.x;
    assert!(bx_after < bx_before - 20.0, "flex sibling moved left: {bx_before} -> {bx_after}");
    assert_live_geometry_matches_full_layout(&mut p2, "flex row shrink");

    // 3. Abspos child growing inside overflow:auto scroller must preserve scrollable range.
    let html3 = "<!doctype html><style>body{margin:0}#sc{position:relative;width:120px;height:100px;overflow:auto}\
        #pop{position:absolute;top:0;left:0;width:100px}</style><body><div id=sc><div id=pop><div style='height:40px'></div></div></div></body>";
    let mut p3 = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p3.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html3.into() }, &mut FixedTextMeasurer);
    p3.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let sh = eval(&mut p3, "const pop=document.getElementById('pop');for(let i=0;i<6;i++){const d=document.createElement('div');d.style.height='40px';pop.appendChild(d);} document.getElementById('sc').scrollHeight");
    assert!(sh.parse::<f32>().unwrap() >= 279.0, "scrollHeight grew with abspos child: {sh}");
    assert_live_geometry_matches_full_layout(&mut p3, "abspos inside scroller");

    // 4. Direct shadowRoot.append(div) must style & lay out; moveBefore must update :focus-within.
    let html4 = "<!doctype html><style>#a:focus-within{color:rgb(255,0,0)}#b:focus-within{color:rgb(0,128,0)}</style>\
        <body><div id=host></div><div id=a><button id=btn>Go</button></div><div id=b></div></body>";
    let mut p4 = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p4.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html4.into() }, &mut FixedTextMeasurer);
    p4.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let sr_h = eval(&mut p4, "const sr=document.getElementById('host').attachShadow({mode:'open'});\
        const d=document.createElement('div');d.style.height='37px';sr.appendChild(d);Math.round(d.getBoundingClientRect().height)");
    assert_eq!(sr_h, "37", "direct shadowRoot.appendChild styled & laid out");
    let fw = eval(&mut p4, "const a=document.getElementById('a'),b=document.getElementById('b'),btn=document.getElementById('btn');\
        btn.focus();const before=getComputedStyle(a).color+'|'+getComputedStyle(b).color;\
        b.moveBefore(btn,null);before+' -> '+getComputedStyle(a).color+'|'+getComputedStyle(b).color");
    assert!(fw.starts_with("rgb(255, 0, 0)|") && fw.ends_with("|rgb(0, 128, 0)"), "moveBefore updates :focus-within: {fw}");

    // 5. z-index change in unchanged topology must invalidate PaintIndex hit order.
    let html5 = "<!doctype html><style>body{margin:0}#w{width:100px;height:100px;position:relative}\
        .box{position:absolute;left:0;top:0;width:80px;height:80px}#lo{z-index:1}#hi{z-index:2}</style>\
        <body><div id=w><div id=lo class=box></div><div id=hi class=box></div></div></body>";
    let mut p5 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p5.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html5.into() }, &mut FixedTextMeasurer);
    p5.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let _ = p5.host.paint_cache.index_for(&p5.host.paint_tree);
    assert_eq!(eval(&mut p5, "document.elementFromPoint(40,40)?.id"), "hi");
    eval(&mut p5, "document.getElementById('lo').style.zIndex='10';0");
    p5.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p5, "document.elementFromPoint(40,40)?.id"), "lo");

    // 6. Local shrink must take the local path, clamp viewport_scroll, and queue a scroll event.
    let html6 = "<!doctype html><style>body{margin:0}#box{display:flow-root;border:1px solid #000}\
        #big{display:flow-root;height:400px}#tail{height:300px}</style>\
        <body><div id=box><div id=big></div></div>\
        <div id=tail></div><script>window.__sc=0;addEventListener('scroll',()=>{window.__sc++;});</script></body>";
    let mut p6 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p6.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html6.into() }, &mut FixedTextMeasurer);
    p6.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    p6.scroll_viewport_to(0.0, 500.0, &mut FixedTextMeasurer);
    let sy_before = p6.paint_tree().viewport_scroll.y;
    assert!(sy_before >= 490.0, "scrolled to bottom: {sy_before}");
    let w6 = Witness::of(&p6, by_id(&p6, "tail"));
    eval(&mut p6, "window.__sc=0;document.getElementById('big').style.height='50px';document.getElementById('box').offsetHeight");
    p6.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!w6.relaid_out(&p6), "local shrink shifts #tail without full layout");
    let max_y = (p6.paint_tree().content_size.height - 200.0).max(0.0);
    assert!((p6.paint_tree().viewport_scroll.y - max_y).abs() < 1.0,
        "viewport_scroll clamped after local shrink: {} vs max {max_y}", p6.paint_tree().viewport_scroll.y);
    assert!(eval(&mut p6, "window.__sc").parse::<u32>().unwrap() >= 1, "scroll event queued on clamp");

    // 7. Removing an abspos descendant whose containing block is outside a flow-root must remove its box.
    let html7 = "<!doctype html><style>body{margin:0}#outer{position:relative;width:200px;height:200px}\
        #fr{display:flow-root;width:100px;height:50px}#abs{position:absolute;left:120px;top:120px;width:40px;height:40px}</style>\
        <body><div id=outer><div id=fr><div id=abs></div></div></div></body>";
    let mut p7 = PageSession::new(Size::new(300., 300.), RuntimeConfig::default());
    p7.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html7.into() }, &mut FixedTextMeasurer);
    p7.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p7, "document.elementFromPoint(130,130)?.id"), "abs");
    eval(&mut p7, "document.getElementById('abs').remove();document.getElementById('fr').offsetHeight");
    p7.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_ne!(eval(&mut p7, "document.elementFromPoint(130,130)?.id || ''"), "abs", "removed abspos box is gone");
    assert_live_geometry_matches_full_layout(&mut p7, "removed external-cb abspos");

    // 8. Abspos content-box with definite height + padding preserves border-box height (80px, not 60px).
    let html8 = "<!doctype html><style>body{margin:0}#p{position:absolute;top:0;left:0;width:100px;height:60px;padding:10px}</style>\
        <body><div id=p><span id=s>a</span></div><div id=other>x</div></body>";
    let mut p8 = PageSession::new(Size::new(300., 300.), RuntimeConfig::default());
    p8.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html8.into() }, &mut FixedTextMeasurer);
    p8.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let w8 = Witness::of(&p8, by_id(&p8, "other"));
    assert_eq!(eval(&mut p8, "document.getElementById('s').textContent='bb';Math.round(document.getElementById('p').getBoundingClientRect().height)"), "80");
    assert!(!w8.relaid_out(&p8), "abspos content-box edit uses local relayout");
    assert_live_geometry_matches_full_layout(&mut p8, "abspos content-box height");

    // 9. Nested :is(.a:has(.on) + .b) + .c and :is(.a + .b) + .c update .c on add and remove.
    let html9 = "<!doctype html><style>:is(.a:has(.on) + .b) + .c{color:rgb(255,0,0)}:is(.p + .q) + .r{color:rgb(0,128,0)}</style>\
        <body><div class=a><span id=t></span></div><div class=b></div><div id=c class=c>x</div>\
        <div id=p></div><div class=q></div><div id=r class=r>y</div></body>";
    let mut p9 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p9.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html9.into() }, &mut FixedTextMeasurer);
    p9.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p9, "document.getElementById('t').classList.add('on');getComputedStyle(document.getElementById('c')).color"), "rgb(255, 0, 0)");
    assert_ne!(eval(&mut p9, "document.getElementById('t').classList.remove('on');getComputedStyle(document.getElementById('c')).color"), "rgb(255, 0, 0)");
    assert_eq!(eval(&mut p9, "document.getElementById('p').classList.add('p');getComputedStyle(document.getElementById('r')).color"), "rgb(0, 128, 0)");
    assert_ne!(eval(&mut p9, "document.getElementById('p').classList.remove('p');getComputedStyle(document.getElementById('r')).color"), "rgb(0, 128, 0)");

    // 10. Removing a candidate's own externally-CB'd abspos ::before removes its ghost box (R3-B1 / Astra #10).
    let html10 = "<!doctype html><style>body{margin:0}#outer{position:relative;width:200px;height:200px;padding-top:40px}\
        .item{display:flow-root;height:30px}.item.sel::before{content:'';position:absolute;left:0;top:0;width:30px;height:30px}</style>\
        <body><div id=outer><div id=it class='item sel'>hi</div></div></body>";
    let mut p10 = PageSession::new(Size::new(300., 300.), RuntimeConfig::default());
    p10.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html10.into() }, &mut FixedTextMeasurer);
    p10.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p10, "document.elementFromPoint(10,10)?.id"), "it");
    eval(&mut p10, "document.getElementById('it').classList.remove('sel');document.getElementById('it').offsetHeight");
    p10.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p10, "document.elementFromPoint(10,10)?.id"), "outer", "removed abspos ::before box no longer hit-tests");

    // 11. Removing a named-counter element inside a flow-root updates later counter(s) text (R3-B2).
    let html11 = "<!doctype html><style>body{margin:0;counter-reset:s}.sec{counter-increment:s}h2::before{content:counter(s)}</style>\
        <body><div id=box style='display:flow-root'><p id=a class=sec>A</p><p id=b>B</p></div><h2 id=h>H</h2></body>";
    let mut p11 = PageSession::new(Size::new(300., 300.), RuntimeConfig::default());
    p11.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html11.into() }, &mut FixedTextMeasurer);
    p11.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let h2_text = |p: &PageSession| -> String {
        p.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
            .filter_map(|it| match it { LineItem::Text(t) => Some(t.text.as_str()), _ => None })
            .collect::<Vec<_>>().join("|")
    };
    assert!(h2_text(&p11).contains("1"), "counter before removal: {}", h2_text(&p11));
    eval(&mut p11, "document.getElementById('a').remove();document.getElementById('box').offsetHeight");
    p11.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(h2_text(&p11).contains("0") && !h2_text(&p11).contains("1"), "counter updated after removal: {}", h2_text(&p11));

    // 12. Block align-content:center recomputes child vertical offset on growth (Astra Additional Blocker).
    let html12 = "<!doctype html><style>body{margin:0}#wrap{align-content:center;height:100px;width:200px}\
        #ch{display:flow-root;height:20px}</style><body><div id=wrap><div id=ch>x</div></div></body>";
    let mut p12 = PageSession::new(Size::new(300., 300.), RuntimeConfig::default());
    p12.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html12.into() }, &mut FixedTextMeasurer);
    p12.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p12, "Math.round(document.getElementById('ch').getBoundingClientRect().top)"), "40");
    assert_eq!(eval(&mut p12, "document.getElementById('ch').style.height='40px';Math.round(document.getElementById('ch').getBoundingClientRect().top)"), "30");
    assert_live_geometry_matches_full_layout(&mut p12, "block align-content center");

    // 13. Moving a visible child into an already-hidden sibling invalidates its cached computed style (Astra #7).
    let html13 = "<!doctype html><style>#vis{color:rgb(255,0,0)}#hid{display:none;color:rgb(0,0,255)}</style>\
        <body><div id=vis><span id=s>x</span><div id=hid></div></div></body>";
    let mut p13 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p13.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html13.into() }, &mut FixedTextMeasurer);
    p13.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p13, "getComputedStyle(document.getElementById('s')).color"), "rgb(255, 0, 0)");
    assert_eq!(eval(&mut p13, "document.getElementById('hid').appendChild(document.getElementById('s'));getComputedStyle(document.getElementById('s')).color"), "rgb(0, 0, 255)");

    // 14. Hiding an ancestor of a shadow host removes its shadow-tree abspos box (Opus R4-B1).
    let html14 = "<!doctype html><style>body{margin:0}#panel{display:flow-root;height:100px}</style>\
        <body><div id=panel><div id=c><div id=x></div></div></div>\
        <script>const sr=document.getElementById('x').attachShadow({mode:'open'});\
        const d=document.createElement('div');d.style.cssText='position:absolute;left:200px;top:10px;width:40px;height:40px';\
        sr.appendChild(d);</script></body>";
    let mut p14 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p14.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html14.into() }, &mut FixedTextMeasurer);
    p14.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p14, "document.elementFromPoint(210,20)?.id"), "x");
    eval(&mut p14, "document.getElementById('c').style.display='none';document.getElementById('panel').offsetHeight");
    p14.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_ne!(eval(&mut p14, "document.elementFromPoint(210,20)?.id || ''"), "x", "shadow abspos removed when host ancestor hidden");

    // 15. Inline textarea vertical-align change moves it within its line (Astra R4 #4).
    let html15 = "<!doctype html><style>body{margin:0}#tall{display:inline-block;width:20px;height:100px}\
        #q{width:60px;height:20px;vertical-align:top}</style>\
        <body><span id=tall></span><textarea id=q>a</textarea></body>";
    let mut p15 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p15.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html15.into() }, &mut FixedTextMeasurer);
    p15.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let top_before: f32 = eval(&mut p15, "document.getElementById('q').getBoundingClientRect().top").parse().unwrap();
    let top_after: f32 = eval(&mut p15, "const q=document.getElementById('q');q.style.verticalAlign='bottom';q.getBoundingClientRect().top").parse().unwrap();
    assert!(top_after > top_before + 40.0, "textarea moved down on vertical-align change: {top_before} -> {top_after}");

    // 16. Removing a list-item counter-increment span updates a later decimal marker (Astra R4 #5).
    let html16 = "<!doctype html><style>body{margin:0;counter-reset:list-item}\
        #fr{display:flow-root;height:40px}#inc{counter-increment:list-item}\
        #li{display:list-item;list-style-type:decimal;margin-left:30px}</style>\
        <body><div id=fr><span id=inc></span></div><div id=li>Item</div></body>";
    let mut p16 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p16.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html16.into() }, &mut FixedTextMeasurer);
    p16.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let marker_text = |p: &PageSession| -> String {
        p.paint_tree().nodes.iter().filter_map(|n| n.marker.as_ref().map(|m| m.text.as_str())).collect::<Vec<_>>().join("|")
    };
    assert!(marker_text(&p16).contains('2'), "decimal marker before: {}", marker_text(&p16));
    eval(&mut p16, "document.getElementById('inc').remove();document.getElementById('fr').offsetHeight");
    p16.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(marker_text(&p16).contains('1') && !marker_text(&p16).contains('2'), "decimal marker after: {}", marker_text(&p16));

    // 17. Moving an option into a blue select invalidates its old red cached color (Astra R4 #6).
    let html17 = "<!doctype html><style>#red{color:rgb(255,0,0)}#sel{color:rgb(0,0,255)}</style>\
        <body><div id=red><option id=o>A</option></div><select id=sel></select></body>";
    let mut p17 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p17.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html17.into() }, &mut FixedTextMeasurer);
    p17.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p17, "getComputedStyle(document.getElementById('o')).color"), "rgb(255, 0, 0)");
    assert_eq!(eval(&mut p17, "document.getElementById('sel').appendChild(document.getElementById('o'));getComputedStyle(document.getElementById('o')).color"), "rgb(0, 0, 255)");

    // 18. Appending a display:none SVG with <filter> publishes its definition into doc_defs_order (Astra R4 #7).
    let html18 = "<!doctype html><body><div id=host></div><div style='filter:url(#f)'>hi</div></body>";
    let mut p18 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p18.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html18.into() }, &mut FixedTextMeasurer);
    p18.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(p18.host.paint_cache.doc_defs_order.is_empty());
    eval(&mut p18, "document.getElementById('host').innerHTML='<svg style=\"display:none\"><defs><filter id=\"f\"><feGaussianBlur stdDeviation=\"2\"/></filter></defs></svg>';document.getElementById('host').offsetHeight");
    p18.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p18.host.paint_cache.doc_defs_order.len(), 1, "hidden SVG filter published into doc_defs_order");

    // 19. Flex-centered abspos popup with top:auto;bottom:auto recenters when growing (Astra R5 #1).
    let html19 = "<!doctype html><style>body{margin:0}#row{position:relative;display:flex;align-items:center;height:100px;width:200px}\
        #pop{position:absolute;width:80px}#in{height:20px}</style><body><div id=row><div id=pop><div id=in></div></div></div></body>";
    let mut p19 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p19.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html19.into() }, &mut FixedTextMeasurer);
    p19.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p19, "Math.round(document.getElementById('pop').getBoundingClientRect().top)"), "40");
    assert_eq!(eval(&mut p19, "document.getElementById('in').style.height='40px';Math.round(document.getElementById('pop').getBoundingClientRect().top)"), "30");

    // 20. Textarea contain-intrinsic-height change updates painted height (Astra R5 #2).
    let html20 = "<!doctype html><style>body{margin:0}#q{display:block;width:100px;height:auto;contain:size;border:0;padding:0;contain-intrinsic-height:40px}</style>\
        <body><textarea id=q>a</textarea></body>";
    let mut p20 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p20.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html20.into() }, &mut FixedTextMeasurer);
    p20.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p20, "Math.round(document.getElementById('q').getBoundingClientRect().height)"), "40");
    assert_eq!(eval(&mut p20, "const q=document.getElementById('q');q.style.containIntrinsicHeight='80px';Math.round(q.getBoundingClientRect().height)"), "80");

    // 21. Appending nonempty option to optgroup inside red select updates select label, width, and inherited option color (Astra R5 #5, R6 #1 / Opus B1).
    let html21 = "<!doctype html><style>#sel{color:rgb(255,0,0)}</style>\
        <body><select id=sel><optgroup id=og label=G></optgroup></select></body>";
    let mut p21 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p21.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html21.into() }, &mut FixedTextMeasurer);
    p21.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let sel_w_before: f32 = eval(&mut p21, "document.getElementById('sel').getBoundingClientRect().width").parse().unwrap();
    let sel_w_after: f32 = eval(&mut p21, "const o=document.createElement('option');o.id='o';o.textContent='LongOptionLabelValue';document.getElementById('og').appendChild(o);document.getElementById('sel').getBoundingClientRect().width").parse().unwrap();
    assert!(sel_w_after > sel_w_before + 30.0, "select width grew with option label: {sel_w_before} -> {sel_w_after}");
    let sel_label = |p: &PageSession| -> String {
        p.paint_tree().find(layout_id(by_id(p, "sel"))).and_then(|n| match &n.content {
            makepad_web_layout::PaintContent::Form(makepad_web_types::FormControlKind::Select { selected_label }) => Some(selected_label.clone()),
            _ => None,
        }).unwrap_or_default()
    };
    assert_eq!(sel_label(&p21), "LongOptionLabelValue");
    eval(&mut p21, "document.getElementById('o').textContent='Updated';document.getElementById('sel').offsetWidth");
    assert_eq!(sel_label(&p21), "Updated", "option.textContent updates select painted label");
    assert_eq!(eval(&mut p21, "document.getElementById('sel').style.color='rgb(0,0,255)';getComputedStyle(document.getElementById('o')).color"), "rgb(0, 0, 255)");

    // 22. html{width:200px;margin:0} keeps content_size.width==400 on vertical growth (Astra R5 #7).
    let html22 = "<!doctype html><style>html{width:200px;margin:0}body{margin:0}#fr{display:flow-root}#in{height:20px}</style>\
        <body><div id=fr><div id=in>x</div></div></body>";
    let mut p22 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p22.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html22.into() }, &mut FixedTextMeasurer);
    p22.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!((p22.paint_tree().content_size.width - 400.0).abs() < 1.0);
    eval(&mut p22, "document.getElementById('in').style.height='60px';document.getElementById('fr').offsetHeight");
    p22.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!((p22.paint_tree().content_size.width - 400.0).abs() < 1.0,
        "content_size.width preserved: {}", p22.paint_tree().content_size.width);

    // 23. A page with an unrelated numbered <ol> still keeps TOC class toggles 100% local (Opus R5 fix-forward).
    let html23 = "<!doctype html><style>body{margin:0}.t.active{font-weight:bold}</style>\
        <body><p id=intro>Intro</p><ul><li><a id=a2 class=t href=#s>Two</a></li></ul><ol><li>Ref 1</li><li>Ref 2</li></ol></body>";
    let mut p23 = PageSession::new(Size::new(400., 300.), RuntimeConfig::default());
    p23.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html23.into() }, &mut FixedTextMeasurer);
    p23.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (a2, intro) = (by_id(&p23, "a2"), by_id(&p23, "intro"));
    let w23 = Witness::of(&p23, intro);
    set_class(&mut p23, a2, "t active");
    assert!(!w23.restyled(&p23), "unrelated <ol> does not disable incremental restyle");
    assert!(!w23.relaid_out(&p23), "unrelated <ol> does not disable local relayout");
    assert_eq!(weights(&p23, a2), vec![700]);

    // 24. First newly inserted decimal <li> inherits body counter-reset:list-item 40 -> 41. (Astra R6 #2 / Opus B2).
    let html24 = "<!doctype html><style>body{margin:0;counter-reset:list-item 40}\
        #fr{display:flow-root;height:60px;overflow:hidden}</style><body><div id=fr></div></body>";
    let mut p24 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p24.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html24.into() }, &mut FixedTextMeasurer);
    p24.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p24, "const li=document.createElement('div');li.style.cssText='display:list-item;list-style-type:decimal;margin-left:30px';li.textContent='x';document.getElementById('fr').appendChild(li);document.getElementById('fr').offsetHeight");
    p24.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let m24: String = p24.paint_tree().nodes.iter().filter_map(|n| n.marker.as_ref().map(|m| m.text.as_str())).collect::<Vec<_>>().join("|");
    assert!(m24.contains("41"), "first inserted decimal marker starts at 41: {m24}");

    // 25. Flex textarea with justify-content:flex-end preserves inner alignment on typing (Astra R6 #3).
    let html25 = "<!doctype html><style>body{margin:0}#q{display:flex;justify-content:flex-end;width:200px;height:30px;border:0;padding:0}</style>\
        <body><textarea id=q>hi</textarea></body>";
    let mut p25 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p25.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html25.into() }, &mut FixedTextMeasurer);
    p25.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let q25 = by_id(&p25, "q");
    let pt25 = crate::hover_fast::tests::center(&p25, q25);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt25.x, y: pt25.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt25.x, y: pt25.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "!".into() },
    ] {
        p25.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p25.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let max_text_right: f32 = p25.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|it| match it { LineItem::Text(t) => Some(t.rect.right()), _ => None })
        .fold(0.0_f32, f32::max);
    assert!(max_text_right > 150.0, "flex-end textarea text stays right-aligned: right={max_text_right}");
    assert_live_geometry_matches_full_layout(&mut p25, "flex textarea justify-content:flex-end");

    // 26. Changing caret-color from red to transparent removes the visible caret box (Astra R6 #5).
    let html26 = "<!doctype html><style>body{margin:0}#q{width:120px;height:30px;caret-color:red}</style>\
        <body><textarea id=q>hi</textarea></body>";
    let mut p26 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p26.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html26.into() }, &mut FixedTextMeasurer);
    p26.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p26, "document.getElementById('q').focus();0");
    p26.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let has_visible_caret = |p: &PageSession| -> bool {
        p.paint_tree().nodes.iter().any(|n| n.id.is_some_and(|id| id.0 >= crate::tree_build::PSEUDO_ID_BASE)
            && (n.border_box.width - 1.0).abs() < 0.1
            && n.style.box_style.background_color.a > 0)
    };
    assert!(has_visible_caret(&p26), "red caret visible when focused");
    eval(&mut p26, "document.getElementById('q').style.caretColor='transparent';0");
    p26.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!has_visible_caret(&p26), "transparent caret removed");

    // 27. Fixed-height parent with position:relative;top:-50px growing child reports exact scrollHeight==80 (Astra R6 #6).
    let html27 = "<!doctype html><style>body{margin:0}#p{height:60px;width:200px}#c{display:flow-root;position:relative;top:-50px;height:40px}</style>\
        <body><div id=p><div id=c>x</div></div></body>";
    let mut p27 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p27.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html27.into() }, &mut FixedTextMeasurer);
    p27.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p27, "document.getElementById('c').style.height='80px';Math.round(document.getElementById('p').scrollHeight)"), "80");

    // 28. Textarea with height:max-content grows when typing a second line (Astra R7 #2).
    let html28 = "<!doctype html><style>body{margin:0}#q{display:block;width:120px;height:max-content;border:0;padding:0}</style>\
        <body><textarea id=q>a</textarea><div id=sib>s</div></body>";
    let mut p28 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p28.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html28.into() }, &mut FixedTextMeasurer);
    p28.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let sib_y_before: f32 = eval(&mut p28, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    let q28 = by_id(&p28, "q");
    let pt28 = crate::hover_fast::tests::center(&p28, q28);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt28.x, y: pt28.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt28.x, y: pt28.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "\nb\nc".into() },
    ] {
        p28.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p28.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let sib_y_after: f32 = eval(&mut p28, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert!(sib_y_after > sib_y_before + 10.0, "max-content textarea grew and shifted sibling: {sib_y_before} -> {sib_y_after}");

    // 29. Repeated textarea caret moves keep host.owners bounded (Astra R7 #6) and scripted blur() skips full restyle.
    let html29 = "<!doctype html><style>body{margin:0}#q{width:120px;height:30px}#q:focus{border-color:blue}</style>\
        <body><textarea id=q>abcdef</textarea><p id=o>other</p></body>";
    let mut p29 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p29.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html29.into() }, &mut FixedTextMeasurer);
    p29.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p29, "document.getElementById('q').focus();0");
    p29.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let owners_before = p29.host.owners.len();
    for _ in 0..20 {
        for key in ["ArrowLeft", "ArrowRight"] {
            p29.handle_command(PageCommand::Input(makepad_web_types::WebInputEvent::KeyDown {
                key: key.into(), code: key.into(), shift: false, ctrl: false, alt: false, meta: false,
            }), &mut FixedTextMeasurer);
            p29.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        }
    }
    assert!(p29.host.owners.len() <= owners_before + 2, "owners did not leak: {owners_before} -> {}", p29.host.owners.len());
    let w29 = Witness::of(&p29, by_id(&p29, "o"));
    eval(&mut p29, "document.getElementById('q').blur();0");
    p29.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!w29.restyled(&p29), "scripted blur() skips full restyle");

    // 30. Block textarea under display:contents underlined ancestor preserves text-decoration on typing (Astra R7 #5, R8 #2).
    let html30 = "<!doctype html><style>body{margin:0}#u{display:contents;text-decoration:underline}#q{display:block;width:120px;height:30px}</style>\
        <body><div id=u><textarea id=q>hi</textarea></div></body>";
    let mut p30 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p30.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html30.into() }, &mut FixedTextMeasurer);
    p30.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let q30 = by_id(&p30, "q");
    let pt30 = crate::hover_fast::tests::center(&p30, q30);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt30.x, y: pt30.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt30.x, y: pt30.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "!".into() },
    ] {
        p30.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p30.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let has_underline = p30.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .any(|it| matches!(it, LineItem::Text(t) if t.decoration.underline));
    assert!(has_underline, "block textarea kept display:contents ancestor underline after typing");

    // 31. Animated color on focused textarea with caret-color:auto updates caret background color (Astra R7 #1).
    let html31 = "<!doctype html><style>body{margin:0}@keyframes c{from{color:rgb(255,0,0)}to{color:rgb(0,0,255)}}\
        #q{width:120px;height:30px;color:rgb(255,0,0);animation:c 100ms linear forwards}</style>\
        <body><textarea id=q>hi</textarea></body>";
    let mut p31 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p31.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html31.into() }, &mut FixedTextMeasurer);
    p31.advance_time(Duration::from_millis(1), true, &mut FixedTextMeasurer);
    eval(&mut p31, "document.getElementById('q').focus();0");
    p31.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
    let caret_b = p31.paint_tree().nodes.iter().find_map(|n| {
        (n.id.is_some_and(|id| id.0 >= crate::tree_build::PSEUDO_ID_BASE) && (n.border_box.width - 1.0).abs() < 0.1)
            .then_some(n.style.box_style.background_color.b)
    }).unwrap_or(0);
    assert!(caret_b > 50, "animated color updated auto caret blue channel: b={caret_b}");

    // 32. Removing a styled leaf from a flow-root drops its cached styles from host.styles (Astra R8 #6).
    let html32 = "<!doctype html><style>body{margin:0}#fr{display:flow-root;height:60px}#leaf{color:red}#leaf::before{content:'x'}</style>\
        <body><div id=fr><span id=leaf>a</span></div></body>";
    let mut p32 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p32.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html32.into() }, &mut FixedTextMeasurer);
    p32.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let leaf = by_id(&p32, "leaf");
    assert!(p32.host.styles.elements.contains_key(&leaf) && p32.host.styles.before.contains_key(&leaf));
    eval(&mut p32, "document.getElementById('leaf').remove();document.getElementById('fr').offsetHeight");
    p32.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!p32.host.styles.elements.contains_key(&leaf) && !p32.host.styles.before.contains_key(&leaf), "removed leaf styles pruned");

    // 33. Textarea align-self safe->unsafe center on focus shifts its top by -10px (Astra R8 #4).
    let html33 = "<!doctype html><style>body{margin:0}#row{display:flex;height:20px;width:200px}\
        #q{box-sizing:border-box;width:80px;height:40px;align-self:safe center}#q:focus{align-self:unsafe center}</style>\
        <body><div id=row><textarea id=q>a</textarea></div></body>";
    let mut p33 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p33.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html33.into() }, &mut FixedTextMeasurer);
    p33.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let top_before: f32 = eval(&mut p33, "document.getElementById('q').getBoundingClientRect().top").parse().unwrap();
    let top_after: f32 = eval(&mut p33, "const q=document.getElementById('q');q.focus();q.getBoundingClientRect().top").parse().unwrap();
    assert!((top_after - (top_before - 10.0)).abs() < 1.0, "safe->unsafe center moved top by -10px: {top_before} -> {top_after}");

    // 34. Block overflow:clip textarea inside wrapper in flex last-baseline row repositions sibling on newline (Astra R8 #1).
    let html34 = "<!doctype html><style>body{margin:0}#row{display:flex;align-items:last baseline;width:300px}\
        #q{display:block;width:100px;height:60px;overflow:clip;border:0;padding:0;line-height:20px}</style>\
        <body><div id=row><div><textarea id=q>a</textarea></div><div id=sib>S</div></div></body>";
    let mut p34 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p34.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html34.into() }, &mut FixedTextMeasurer);
    p34.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let q34 = by_id(&p34, "q");
    let pt34 = crate::hover_fast::tests::center(&p34, q34);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt34.x, y: pt34.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt34.x, y: pt34.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "\nb".into() },
    ] {
        p34.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p34.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_live_geometry_matches_full_layout(&mut p34, "wrapped clip textarea in last-baseline flex row");

    // 34b. Default overflow:auto block textarea directly in flex last-baseline row repositions sibling on newline (Opus R9 #2, Astra R9 #1).
    let html34b = "<!doctype html><style>body{margin:0}#row{display:flex;align-items:last baseline;width:300px}\
        #q{display:block;width:100px;height:60px;border:0;padding:0;line-height:20px}</style>\
        <body><div id=row><textarea id=q>a</textarea><div id=sib>S</div></div></body>";
    let mut p34b = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p34b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html34b.into() }, &mut FixedTextMeasurer);
    p34b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let q34b = by_id(&p34b, "q");
    let pt34b = crate::hover_fast::tests::center(&p34b, q34b);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt34b.x, y: pt34b.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt34b.x, y: pt34b.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "\nb".into() },
    ] {
        p34b.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p34b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_live_geometry_matches_full_layout(&mut p34b, "overflow:auto textarea in last-baseline flex row");

    // 35. Slotted textarea inside underlined display:contents shadow wrapper keeps underline on typing (Opus R9 #1, Astra R9 #2).
    let html35 = "<!doctype html><style>body{margin:0}#q{display:block;width:120px;height:30px}</style>\
        <body><div id=host><textarea id=q>hi</textarea></div>\
        <script>const sr=document.getElementById('host').attachShadow({mode:'open'});\
        sr.innerHTML='<div style=\"display:contents;text-decoration:underline\"><slot></slot></div>';</script></body>";
    let mut p35 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p35.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html35.into() }, &mut FixedTextMeasurer);
    p35.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let q35 = by_id(&p35, "q");
    let pt35 = crate::hover_fast::tests::center(&p35, q35);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt35.x, y: pt35.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt35.x, y: pt35.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "!".into() },
    ] {
        p35.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p35.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let has_slotted_ul = p35.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .any(|it| matches!(it, LineItem::Text(t) if t.decoration.underline));
    assert!(has_slotted_ul, "slotted textarea kept shadow underline after typing");

    // 36. Collapsing a column flex item (flex_item_ok branch) shifts following sibling up (Astra R9 #4).
    let html36 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;width:200px}\
        #a{height:40px}#b{height:20px}</style><body><div id=col><div id=a>A</div><div id=b>B</div></div></body>";
    let mut p36 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p36.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html36.into() }, &mut FixedTextMeasurer);
    p36.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p36, "Math.round(document.getElementById('b').getBoundingClientRect().top)"), "40");
    assert_eq!(eval(&mut p36, "document.getElementById('a').style.visibility='collapse';Math.round(document.getElementById('b').getBoundingClientRect().top)"), "0");

    // 37. replaceChild/replaceChildren prune detached styled leaf & display:contents textarea owners even when JS holds refs (Astra R9 #3 & #6).
    let html37 = "<!doctype html><style>body{margin:0}#fr{display:flow-root;height:60px}#leaf{color:red}#ta{display:contents}</style>\
        <body><div id=fr><span id=leaf>a</span><textarea id=ta>val</textarea></div></body>";
    let mut p37 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p37.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html37.into() }, &mut FixedTextMeasurer);
    p37.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (leaf37, ta37) = (by_id(&p37, "leaf"), by_id(&p37, "ta"));
    assert!(p37.host.styles.elements.contains_key(&leaf37));
    eval(&mut p37, "window.__keep1=document.getElementById('leaf');window.__keep2=document.getElementById('ta');\
        const rep=document.createElement('span');document.getElementById('fr').replaceChild(rep,window.__keep1);\
        window.__keep2.remove();document.getElementById('fr').offsetHeight");
    p37.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!p37.host.styles.elements.contains_key(&leaf37), "replaceChild pruned removed leaf style");
    assert!(!p37.host.owners.values().any(|&n| n == ta37), "removed display:contents textarea owner pruned");

    // 38. Moving a live node into a detached parent prunes its cached style and owners (Astra R10 #1).
    let html38 = "<!doctype html><style>body{margin:0}#fr{display:flow-root;height:60px}#leaf{color:red}#ta{display:contents}</style>\
        <body><div id=fr><span id=leaf>a</span><textarea id=ta>val</textarea></div></body>";
    let mut p38 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p38.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html38.into() }, &mut FixedTextMeasurer);
    p38.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (leaf38, ta38) = (by_id(&p38, "leaf"), by_id(&p38, "ta"));
    eval(&mut p38, "window.__d=document.createElement('div');window.__d.appendChild(document.getElementById('leaf'));\
        window.__d.appendChild(document.getElementById('ta'));document.getElementById('fr').offsetHeight");
    p38.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!p38.host.styles.elements.contains_key(&leaf38), "detached appendChild pruned leaf style");
    assert!(!p38.host.owners.values().any(|&n| n == ta38), "detached appendChild pruned display:contents textarea owner");

    // 39. Flex column item `order` change reorders siblings (Astra R10 #3).
    let html39 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;width:200px}\
        #a{height:40px}#b{height:20px}</style><body><div id=col><div id=a>A</div><div id=b>B</div></div></body>";
    let mut p39 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p39.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html39.into() }, &mut FixedTextMeasurer);
    p39.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p39, "document.getElementById('a').style.order='1';Math.round(document.getElementById('b').getBoundingClientRect().top)"), "0");
    assert_eq!(eval(&mut p39, "Math.round(document.getElementById('a').getBoundingClientRect().top)"), "20");

    // 40. Paint-only :focus color change inside underlined display:contents wrapper keeps underline (Astra R10 #4).
    let html40 = "<!doctype html><style>body{margin:0}#u{display:contents;text-decoration:underline}\
        #f{color:black}#f:focus{color:red}</style><body><div id=u><div id=f tabindex=0>hi</div></div></body>";
    let mut p40 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p40.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html40.into() }, &mut FixedTextMeasurer);
    p40.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p40, "document.getElementById('f').focus();0");
    p40.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let has_ul40 = p40.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .any(|it| matches!(it, LineItem::Text(t) if t.decoration.underline));
    assert!(has_ul40, "focus color change kept display:contents ancestor underline");

    // 41. XHTML querySelector matches HTML-namespace tags case-sensitively (Astra R10 #5).
    let html41 = "<!doctype html><body><script>const x=document.implementation.createDocument('http://www.w3.org/1999/xhtml','html',null);\
        const d=x.createElementNS('http://www.w3.org/1999/xhtml','div');x.documentElement.appendChild(d);\
        window.__xr = (x.querySelector('DIV')===null) + ',' + (x.querySelector('div')===d);</script></body>";
    let mut p41 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p41.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html41.into() }, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p41, "window.__xr"), "true,true");

    // 42. detached.replaceChildren(liveNode) prunes liveNode's cached style and owners (Astra R11 #1, Opus R1).
    let html42 = "<!doctype html><style>body{margin:0}#fr{display:flow-root;height:60px}#leaf{color:red}#ta{display:contents}</style>\
        <body><div id=fr><span id=leaf>a</span><textarea id=ta>val</textarea></div></body>";
    let mut p42 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p42.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html42.into() }, &mut FixedTextMeasurer);
    p42.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (leaf42, ta42) = (by_id(&p42, "leaf"), by_id(&p42, "ta"));
    eval(&mut p42, "window.__d1=document.createElement('div');window.__d1.replaceChildren(document.getElementById('leaf'));\
        window.__d2=document.createElement('div');const ph=document.createElement('span');window.__d2.appendChild(ph);\
        window.__d2.replaceChild(document.getElementById('ta'),ph);document.getElementById('fr').offsetHeight");
    p42.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!p42.host.styles.elements.contains_key(&leaf42), "detached.replaceChildren pruned leaf style");
    assert!(!p42.host.owners.values().any(|&n| n == ta42), "detached.replaceChild pruned display:contents textarea owner");

    // 43. Column flex item switching from width:80px to width:auto stretches to 200px (Astra R11 #2).
    let html43 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;width:200px}\
        #ch{display:flex;width:80px;height:30px}</style><body><div id=col><div id=ch>x</div></div></body>";
    let mut p43 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p43.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html43.into() }, &mut FixedTextMeasurer);
    p43.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p43, "Math.round(document.getElementById('ch').getBoundingClientRect().width)"), "80");
    assert_eq!(eval(&mut p43, "document.getElementById('ch').style.width='auto';Math.round(document.getElementById('ch').getBoundingClientRect().width)"), "200");

    // 44. Paint-only color change on parent above display:contents child with same explicit black color preserves child's black text (Astra R11 #3, R12 #1).
    let html44 = "<!doctype html><style>body{margin:0}#p{color:rgb(0,0,0)}#p.on{color:rgb(0,128,0)}\
        #w{display:contents;color:rgb(0,0,0);text-decoration:underline}</style><body><div id=p><div id=w>hi</div></div></body>";
    let mut p44 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p44.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html44.into() }, &mut FixedTextMeasurer);
    p44.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p44, "document.getElementById('p').classList.add('on');0");
    p44.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let frags44: Vec<_> = p44.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|it| match it { LineItem::Text(t) => Some((t.color, t.decoration.underline)), _ => None }).collect();
    assert!(frags44.iter().any(|&(c, ul)| ul && c.g == 0), "display:contents child kept underline & explicit black color: {frags44:?}");

    // 44b. Explicit-black inline-block wrapping display:contents child inside color-changing parent preserves child's underline (Astra R13 #1a).
    let html44b = "<!doctype html><style>body{margin:0}#p{color:rgb(0,0,0)}#p.on{color:rgb(0,128,0)}\
        #ib{display:inline-block;color:rgb(0,0,0)}#w{display:contents;color:rgb(0,0,0);text-decoration:underline}</style>\
        <body><div id=p><div id=ib><span id=w>hi</span></div></div></body>";
    let mut p44b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p44b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html44b.into() }, &mut FixedTextMeasurer);
    p44b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p44b, "document.getElementById('p').classList.add('on');0");
    p44b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let frags44b: Vec<_> = p44b.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|it| match it { LineItem::Text(t) => Some((t.color, t.decoration.underline)), _ => None }).collect();
    assert!(frags44b.iter().any(|&(c, ul)| ul && c.g == 0), "display:contents inside inline-block kept underline & black: {frags44b:?}");

    // 44c. ::before { display:contents; content:'x'; color:blue } on color-changing parent keeps blue text (Astra R13 #1b).
    let html44c = "<!doctype html><style>body{margin:0}#p{color:rgb(0,0,0)}#p.on{color:rgb(0,128,0)}\
        #p::before{display:contents;content:'x';color:rgb(0,0,255)}</style><body><div id=p>hi</div></body>";
    let mut p44c = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p44c.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html44c.into() }, &mut FixedTextMeasurer);
    p44c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p44c, "document.getElementById('p').classList.add('on');0");
    p44c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let frags44c: Vec<_> = p44c.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|it| match it { LineItem::Text(t) => Some((t.text.clone(), t.color)), _ => None }).collect();
    assert!(frags44c.iter().any(|(txt, c)| txt == "x" && c.b == 255 && c.g == 0), "display:contents ::before kept blue: {frags44c:?}");

    // 45. Auto-width flow-root inside width:max-content block shrinks ancestor when child shrinks (Astra R12 #2).
    let html45 = "<!doctype html><style>body{margin:0}#outer{width:max-content}#fr{display:flow-root;height:30px}</style>\
        <body><div id=outer><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></body>";
    let mut p45 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p45.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html45.into() }, &mut FixedTextMeasurer);
    p45.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p45, "Math.round(document.getElementById('outer').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p45, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('outer').getBoundingClientRect().width)"), "40");

    // 45b. Percentage-width wrapper between shrink-to-fit ancestor (max-content & float) and flow-root shrinks ancestor (Opus R13 #1, Astra R13 #2).
    for outer_css in ["width:max-content", "float:left"] {
        let html45b = format!("<!doctype html><style>body{{margin:0}}#outer{{{outer_css}}}#mid{{width:100%}}#fr{{display:flow-root;height:30px}}</style>\
            <body><div id=outer><div id=mid><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></div></body>");
        let mut p45b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p45b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html45b }, &mut FixedTextMeasurer);
        p45b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p45b, "Math.round(document.getElementById('outer').getBoundingClientRect().width)"), "160", "{outer_css} initial");
        assert_eq!(eval(&mut p45b, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('outer').getBoundingClientRect().width)"), "40", "{outer_css} shrunk");
    }

    // 46. Toggling ::before { display:contents; content:'x' } on a flow-root does not leak host.owners (Astra R12 #3).
    let html46 = "<!doctype html><style>body{margin:0}#fr{display:flow-root;width:120px;height:40px}\
        #fr.on::before{display:contents;content:'x'}</style><body><div id=fr>hi</div></body>";
    let mut p46 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p46.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html46.into() }, &mut FixedTextMeasurer);
    p46.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let base_owners = p46.host.owners.len();
    for _ in 0..10 {
        eval(&mut p46, "document.getElementById('fr').classList.add('on');document.getElementById('fr').offsetHeight");
        eval(&mut p46, "document.getElementById('fr').classList.remove('on');document.getElementById('fr').offsetHeight");
    }
    assert_eq!(p46.host.owners.len(), base_owners, "toggling display:contents ::before leaks 0 owners");

    // 47. Ancestor ::first-letter stays blue when fixed-height flow-root child changes color (Astra R14 #1).
    let html47 = "<!doctype html><style>body{margin:0}#outer::first-letter{color:rgb(0,0,255)}\
        #fr{display:flow-root;height:40px;color:rgb(0,0,0)}#fr.on{color:rgb(0,128,0)}</style>\
        <body><div id=outer><div id=fr>Hello</div></div></body>";
    let mut p47 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p47.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html47.into() }, &mut FixedTextMeasurer);
    p47.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p47, "document.getElementById('fr').classList.add('on');0");
    p47.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let frags47: Vec<_> = p47.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|it| match it { LineItem::Text(t) => Some((t.text.clone(), t.color)), _ => None }).collect();
    assert!(frags47.iter().any(|(txt, c)| txt == "H" && c.b == 255 && c.g == 0), "ancestor ::first-letter H stayed blue: {frags47:?}");
    assert!(frags47.iter().any(|(txt, c)| txt == "ello" && c.g == 128), "remaining text turned green: {frags47:?}");

    // 48. Row flex item with width:100px; min-width:0; flex-basis:content shrinks 160 -> 40 (Astra R14 #2).
    let html48 = "<!doctype html><style>body{margin:0}#row{display:flex;width:400px}\
        #item{width:100px;min-width:0;flex-basis:content}#fr{display:flow-root;height:30px}</style>\
        <body><div id=row><div id=item><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></div></body>";
    let mut p48 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p48.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html48.into() }, &mut FixedTextMeasurer);
    p48.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p48, "Math.round(document.getElementById('item').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p48, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('item').getBoundingClientRect().width)"), "40");

    // 49. Abspos with opposing insets left:0; right:0 AND width:max-content shrinks 160 -> 40 (Astra R14 #3).
    let html49 = "<!doctype html><style>body{margin:0}#pop{position:absolute;top:0;left:0;right:0;width:max-content}</style>\
        <body><div id=pop><div id=ch style='width:160px;height:20px'></div></div></body>";
    let mut p49 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p49.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html49.into() }, &mut FixedTextMeasurer);
    p49.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p49, "Math.round(document.getElementById('pop').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p49, "const pop=document.getElementById('pop');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';pop.replaceChildren(n);Math.round(document.getElementById('pop').getBoundingClientRect().width)"), "40");

    // 50. Row flex item with flex:1 (min-width:auto) in 100px row shrinks 160 -> 100 (Opus R15 #1).
    let html50 = "<!doctype html><style>body{margin:0}#row{display:flex;width:100px}\
        #item{flex:1}#fr{display:flow-root;height:30px}</style>\
        <body><div id=row><div id=item><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></div></body>";
    let mut p50 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p50.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html50.into() }, &mut FixedTextMeasurer);
    p50.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p50, "Math.round(document.getElementById('item').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p50, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('item').getBoundingClientRect().width)"), "100");

    // 51. Row flex item with flex:0 1 0px (min-width:auto) shrinks 160 -> 40 (Astra R15 #1).
    let html51 = "<!doctype html><style>body{margin:0}#row{display:flex;width:400px}\
        #item{flex:0 1 0px}#fr{display:flow-root;height:30px}</style>\
        <body><div id=row><div id=item><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></div></body>";
    let mut p51 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p51.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html51.into() }, &mut FixedTextMeasurer);
    p51.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p51, "Math.round(document.getElementById('item').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p51, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('item').getBoundingClientRect().width)"), "40");

    // 52. Abspos inside positioned row flex container ignores flex-basis:100px and shrinks 160 -> 40 (Astra R15 #2).
    let html52 = "<!doctype html><style>body{margin:0}#row{display:flex;position:relative;width:400px;height:100px}\
        #pop{position:absolute;left:0;top:0;width:auto;min-width:0;flex-basis:100px}#fr{display:flow-root;height:30px}</style>\
        <body><div id=row><div id=pop><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></div></body>";
    let mut p52 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p52.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html52.into() }, &mut FixedTextMeasurer);
    p52.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p52, "Math.round(document.getElementById('pop').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p52, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('pop').getBoundingClientRect().width)"), "40");

    // 53. Changing justify-self on abspos moves getBoundingClientRect().left from 0 -> 100 (Astra R15 #3).
    let html53 = "<!doctype html><style>body{margin:0}#cb{position:relative;width:300px;height:100px}\
        #pop{position:absolute;left:0;right:0;top:0;width:100px;height:20px;justify-self:start}#pop.c{justify-self:center}</style>\
        <body><div id=cb><div id=pop>x</div></div></body>";
    let mut p53 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p53.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html53.into() }, &mut FixedTextMeasurer);
    p53.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p53, "Math.round(document.getElementById('pop').getBoundingClientRect().left)"), "0");
    assert_eq!(eval(&mut p53, "document.getElementById('pop').classList.add('c');Math.round(document.getElementById('pop').getBoundingClientRect().left)"), "100");

    // 54. Horizontal abspos inside vertical-rl CB with left:0; right:0; justify-self:stretch; align-self:start shrinks 160 -> 40 (Astra R15 #4).
    let html54 = "<!doctype html><style>body{margin:0}#cb{position:relative;writing-mode:vertical-rl;width:300px;height:200px}\
        #pop{position:absolute;writing-mode:horizontal-tb;width:auto;left:0;right:0;top:0;justify-self:stretch;align-self:start}</style>\
        <body><div id=cb><div id=pop><div id=ch style='width:160px;height:20px'></div></div></div></body>";
    let mut p54 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p54.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html54.into() }, &mut FixedTextMeasurer);
    p54.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p54, "Math.round(document.getElementById('pop').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p54, "const pop=document.getElementById('pop');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';pop.replaceChildren(n);Math.round(document.getElementById('pop').getBoundingClientRect().width)"), "40");

    // 55. display:flex; width:max-content with growing flex:1 1 0px; min-width:0 item shrinks 160 -> 40 (Astra R16 #1).
    let html55 = "<!doctype html><style>body{margin:0}#row{display:flex;width:max-content}\
        #item{flex:1 1 0px;min-width:0}#fr{display:flow-root;height:30px}</style>\
        <body><div id=row><div id=item><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></div></body>";
    let mut p55 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p55.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html55.into() }, &mut FixedTextMeasurer);
    p55.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p55, "Math.round(document.getElementById('row').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p55, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('row').getBoundingClientRect().width)"), "40");

    // 56. Changing grid-column on abspos inside positioned grid moves left from 0 -> 100 (Astra R16 #2).
    let html56 = "<!doctype html><style>body{margin:0}#g{display:grid;position:relative;grid-template-columns:100px 100px;width:200px;height:80px}\
        #pop{position:absolute;left:0;top:0;width:40px;height:20px;grid-column:1 / 2}#pop.c2{grid-column:2 / 3}</style>\
        <body><div id=g><div id=pop>x</div></div></body>";
    let mut p56 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p56.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html56.into() }, &mut FixedTextMeasurer);
    p56.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p56, "Math.round(document.getElementById('pop').getBoundingClientRect().left)"), "0");
    assert_eq!(eval(&mut p56, "document.getElementById('pop').classList.add('c2');Math.round(document.getElementById('pop').getBoundingClientRect().left)"), "100");

    // 57. Changing textarea direction from LTR to RTL with align-self:self-start in flex column moves left 0 -> 200 (Astra R16 #3).
    let html57 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;width:300px;direction:ltr}\
        #ta{box-sizing:border-box;width:100px;height:30px;margin:0;align-self:self-start}#ta.rtl{direction:rtl}</style>\
        <body><div id=col><textarea id=ta>hi</textarea></div></body>";
    let mut p57 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p57.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html57.into() }, &mut FixedTextMeasurer);
    p57.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p57, "Math.round(document.getElementById('ta').getBoundingClientRect().left)"), "0");
    assert_eq!(eval(&mut p57, "document.getElementById('ta').classList.add('rtl');Math.round(document.getElementById('ta').getBoundingClientRect().left)"), "200");

    // 58. vertical-rl flex column with contain:inline-size; width:max-content shrinks horizontally 160 -> 40 (Astra R16 #4).
    let html58 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;writing-mode:vertical-rl;contain:inline-size;width:max-content;height:100px}\
        #fr{writing-mode:horizontal-tb;display:flow-root;height:30px}</style>\
        <body><div id=col><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></body>";
    let mut p58 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p58.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html58.into() }, &mut FixedTextMeasurer);
    p58.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p58, "Math.round(document.getElementById('col').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p58, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('col').getBoundingClientRect().width)"), "40");

    // 59. Typing into flex:0 0 content textarea in wide flex row grows its width and shifts following sibling (Astra R17 #1).
    let html59 = "<!doctype html><style>body{margin:0}#row{display:flex;width:400px}\
        #ta{display:block;width:100px;height:30px;min-width:0;flex:0 0 content;border:0;padding:0;font-size:16px}\
        #next{width:40px;height:30px}</style><body><div id=row><textarea id=ta>a</textarea><div id=next></div></div></body>";
    let mut p59 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p59.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html59.into() }, &mut FixedTextMeasurer);
    p59.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let w59_before: f64 = eval(&mut p59, "document.getElementById('ta').getBoundingClientRect().width").parse().unwrap();
    let x59_before: f64 = eval(&mut p59, "document.getElementById('next').getBoundingClientRect().left").parse().unwrap();
    let ta59 = by_id(&p59, "ta");
    let pt59 = crate::hover_fast::tests::center(&p59, ta59);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt59.x, y: pt59.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt59.x, y: pt59.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "wwwwwwwwwwwwwwwwwwww".into() },
    ] {
        p59.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p59.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let w59_after: f64 = eval(&mut p59, "document.getElementById('ta').getBoundingClientRect().width").parse().unwrap();
    let x59_after: f64 = eval(&mut p59, "document.getElementById('next').getBoundingClientRect().left").parse().unwrap();
    assert!(w59_after > w59_before + 40.0, "flex:0 0 content textarea widened: {w59_before} -> {w59_after}");
    assert!(x59_after > x59_before + 40.0, "following flex sibling shifted right: {x59_before} -> {x59_after}");

    // 60. Grid max-content track (with and without contain:inline-size) with width:100%; min-width:0 item shrinks 160 -> 40 (Astra R17 #2, R18 #1).
    for extra in ["", "contain:inline-size;"] {
        let html60 = format!("<!doctype html><style>body{{margin:0}}#g{{display:grid;width:300px;{extra}grid-template-columns:max-content 1fr}}\
            #item{{width:100%;min-width:0}}#fr{{display:flow-root;height:30px}}</style>\
            <body><div id=g><div id=item><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div><div id=col2>b</div></div></body>");
        let mut p60 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p60.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html60 }, &mut FixedTextMeasurer);
        p60.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p60, "Math.round(document.getElementById('col2').getBoundingClientRect().left)"), "160", "grid({extra}) initial");
        assert_eq!(eval(&mut p60, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('col2').getBoundingClientRect().left)"), "40", "grid({extra}) shrunk");
    }

    // 61. Table cell with contain:inline-size; vertical-align:top shrinks column when flow-root child shrinks (Astra R17 #3).
    let html61 = "<!doctype html><style>body{margin:0}table{border-collapse:collapse}\
        td{contain:inline-size;vertical-align:top;padding:0}#fr{display:flow-root;height:30px}</style>\
        <body><table><tr><td id=cell><div><div id=fr><div id=ch style='width:160px;height:20px'></div></div></div></td></tr></table></body>";
    let mut p61 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p61.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html61.into() }, &mut FixedTextMeasurer);
    p61.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p61, "Math.round(document.getElementById('cell').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p61, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('cell').getBoundingClientRect().width)"), "40");

    // 62. Vertical shift in fixed-height static parent moves both wrapped and direct externally-CB'd static-pos popups down by 20px (Astra R17 #4, Opus/Astra R18 #2).
    for body62 in [
        "<div id=p><div id=fr><div style='height:20px'></div></div><div id=sib><div id=pop></div></div><div id=pop2></div></div>",
        "<div id=p><div id=fr><div style='height:20px'></div></div><div id=pop></div></div>",
    ] {
        let html62 = format!("<!doctype html><style>body{{margin:0}}#p{{height:120px}}#fr{{display:flow-root}}\
            #pop,#pop2{{position:absolute;top:auto;bottom:auto;width:20px;height:20px}}</style><body>{body62}</body>");
        let mut p62 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p62.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html62 }, &mut FixedTextMeasurer);
        p62.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p62, "Math.round(document.getElementById('pop').getBoundingClientRect().top)"), "20");
        assert_eq!(eval(&mut p62, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='40px';fr.replaceChildren(n);Math.round(document.getElementById('pop').getBoundingClientRect().top)"), "40");
        if body62.contains("pop2") {
            assert_eq!(eval(&mut p62, "Math.round(document.getElementById('pop2').getBoundingClientRect().top)"), "40");
        }
    }

    // 63. Typing in a width:100% block textarea inside grid-template-columns:max-content 1fr widens track and moves col2 right (Astra R18 #3).
    let html63 = "<!doctype html><style>body{margin:0}#g{display:grid;width:400px;grid-template-columns:max-content 1fr}\
        #ta{display:block;width:100%;min-width:0;height:30px;border:0;padding:0;font-size:16px}</style>\
        <body><div id=g><textarea id=ta>a</textarea><div id=col2>b</div></div></body>";
    let mut p63 = PageSession::new(Size::new(400., 200.), RuntimeConfig::default());
    p63.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html63.into() }, &mut FixedTextMeasurer);
    p63.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let x63_before: f64 = eval(&mut p63, "document.getElementById('col2').getBoundingClientRect().left").parse().unwrap();
    let ta63 = by_id(&p63, "ta");
    let pt63 = crate::hover_fast::tests::center(&p63, ta63);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt63.x, y: pt63.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt63.x, y: pt63.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "wwwwwwwwwwwwwwwwwwww".into() },
    ] {
        p63.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p63.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let x63_after: f64 = eval(&mut p63, "document.getElementById('col2').getBoundingClientRect().left").parse().unwrap();
    assert!(x63_after > x63_before + 40.0, "grid max-content track widened for width:100% textarea: {x63_before} -> {x63_after}");
    assert_live_geometry_matches_full_layout(&mut p63, "grid max-content width:100% textarea");

    // 64. Typing into percentage-height textarea inside auto-height block grows textarea and shifts sibling down (Astra R19 #1).
    let html64 = "<!doctype html><style>body{margin:0}#ta{display:block;width:120px;height:50%;border:0;padding:0;line-height:20px}</style>\
        <body><div id=wrap><textarea id=ta>a</textarea><div id=sib>s</div></div></body>";
    let mut p64 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p64.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html64.into() }, &mut FixedTextMeasurer);
    p64.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let y64_before: f64 = eval(&mut p64, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    let ta64 = by_id(&p64, "ta");
    let pt64 = crate::hover_fast::tests::center(&p64, ta64);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt64.x, y: pt64.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt64.x, y: pt64.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "\nb\nc".into() },
    ] {
        p64.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p64.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let y64_after: f64 = eval(&mut p64, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert!(y64_after > y64_before + 20.0, "percentage-height textarea grew and shifted sibling: {y64_before} -> {y64_after}");
    assert_live_geometry_matches_full_layout(&mut p64, "percentage-height textarea");

    // 65. overflow:clip textarea in 40px flex column grows automatic min-height to 60px when typing 3 lines (Astra R19 #2).
    let html65 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;height:40px}\
        #ta{display:block;width:120px;height:100px;min-width:0;min-height:auto;overflow:clip;line-height:20px;border:0;padding:0}\
        #sib{flex-shrink:0;height:20px}</style><body><div id=col><textarea id=ta>a</textarea><div id=sib>s</div></div></body>";
    let mut p65 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p65.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html65.into() }, &mut FixedTextMeasurer);
    p65.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p65, "Math.round(document.getElementById('sib').getBoundingClientRect().top)"), "20");
    let ta65 = by_id(&p65, "ta");
    let pt65 = crate::hover_fast::tests::center(&p65, ta65);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt65.x, y: pt65.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt65.x, y: pt65.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "\nb\nc".into() },
    ] {
        p65.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p65.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p65, "Math.round(document.getElementById('sib').getBoundingClientRect().top)"), "60");
    assert_live_geometry_matches_full_layout(&mut p65, "overflow:clip textarea in flex column");

    // 66. Vertical shift with nested left float in shared BFC moves cleared following flow-root from x=80 to x=0 (Astra R19 #3).
    let html66 = "<!doctype html><style>body{margin:0}#p{width:300px;height:120px}\
        #fl{float:left;width:80px;height:60px}#fr1,#fr2{display:flow-root;width:100px}</style>\
        <body><div id=p><div><div id=fl></div></div><div id=fr1><div style='height:20px'></div></div><div id=fr2 style='height:20px'></div></div></body>";
    let mut p66 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p66.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html66.into() }, &mut FixedTextMeasurer);
    p66.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p66, "Math.round(document.getElementById('fr2').getBoundingClientRect().left)"), "80");
    assert_eq!(eval(&mut p66, "const fr=document.getElementById('fr1');const n=document.createElement('div');n.style.height='80px';fr.replaceChildren(n);Math.round(document.getElementById('fr2').getBoundingClientRect().left)"), "0");

    // 67. Textarea with flex:0 0 50% in auto-height flex column grows from 1 to 3 lines and shifts sibling down by 40px (Astra R20 #1).
    let html67 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column}\
        #ta{display:block;flex:0 0 50%;width:120px;height:30px;line-height:20px;border:0;padding:0}\
        #sib{height:20px}</style><body><div id=col><textarea id=ta>a</textarea><div id=sib>s</div></div></body>";
    let mut p67 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p67.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html67.into() }, &mut FixedTextMeasurer);
    p67.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let y67_before: f64 = eval(&mut p67, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    let ta67 = by_id(&p67, "ta");
    let pt67 = crate::hover_fast::tests::center(&p67, ta67);
    for ev in [
        makepad_web_types::WebInputEvent::MouseDown { x: pt67.x, y: pt67.y, button: 0, clicks: 1 },
        makepad_web_types::WebInputEvent::MouseUp { x: pt67.x, y: pt67.y, button: 0 },
        makepad_web_types::WebInputEvent::TextInput { text: "\nb\nc".into() },
    ] {
        p67.handle_command(PageCommand::Input(ev), &mut FixedTextMeasurer);
    }
    p67.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let y67_after: f64 = eval(&mut p67, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert!((y67_after - y67_before - 40.0).abs() < 1.0, "flex:0 0 50% column textarea shifted sibling by 40px: {y67_before} -> {y67_after}");
    assert_live_geometry_matches_full_layout(&mut p67, "flex:0 0 50% textarea in auto-height column");

    // 68. Text edit inside fixed-height child under ancestor line-clamp:1 retains exactly 1 painted line (Astra R20 #2).
    let html68 = "<!doctype html><style>body{margin:0}#clamp{line-clamp:1}#inner{height:80px;white-space:pre}</style>\
        <body><div id=clamp><div id=inner>a</div></div></body>";
    let mut p68 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p68.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html68.into() }, &mut FixedTextMeasurer);
    p68.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p68, "document.getElementById('inner').textContent='a\\nb';0");
    p68.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let inner68 = by_id(&p68, "inner");
    let lines68 = p68.paint_tree().find(layout_id(inner68)).map_or(0, |n| n.lines.len());
    assert_eq!(lines68, 1, "ancestor line-clamp:1 kept exactly 1 line after text edit");
    assert_live_geometry_matches_full_layout(&mut p68, "ancestor line-clamp text edit");

    // 69. Ordinary column flex item with flex:0 0 50%; height:20px; overflow:hidden grows to 60px when child grows (Astra R21 #1).
    let html69 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column}\
        #item{width:120px;height:20px;flex:0 0 50%;overflow:hidden}#sib{height:20px}</style>\
        <body><div id=col><div id=item><div style='height:20px'></div></div><div id=sib>s</div></div></body>";
    let mut p69 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p69.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html69.into() }, &mut FixedTextMeasurer);
    p69.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p69, "Math.round(document.getElementById('sib').getBoundingClientRect().top)"), "20");
    assert_eq!(eval(&mut p69, "const it=document.getElementById('item');const n=document.createElement('div');n.style.height='60px';it.replaceChildren(n);Math.round(document.getElementById('sib').getBoundingClientRect().top)"), "60");
    assert_live_geometry_matches_full_layout(&mut p69, "column flex item flex:0 0 50% growth");

    // 70. Text edit AND paint-only :focus/:blur inside abspos under clamped-out opacity:0.5 ancestor preserves painted opacity 0.5 (Astra R21 #2, R22 #2).
    let html70 = "<!doctype html><style>body{margin:0}#cb{position:relative;width:200px}#clamp{line-clamp:1;width:200px}\
        #l1,#fade{font-size:16px;line-height:20px}#fade{opacity:0.5}#pop{position:absolute;top:40px;left:10px;width:60px;height:20px}\
        #pop:focus{cursor:pointer}</style>\
        <body><div id=cb><div id=clamp><div id=l1>visible line</div><div id=fade>clamped line<div id=pop tabindex=0>x</div></div></div></div></body>";
    let mut p70 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p70.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html70.into() }, &mut FixedTextMeasurer);
    p70.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let pop70 = by_id(&p70, "pop");
    let op_before = p70.paint_tree().find(layout_id(pop70)).expect("pop").style.box_style.opacity;
    eval(&mut p70, "document.getElementById('pop').textContent='y';0");
    p70.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let op_text = p70.paint_tree().find(layout_id(pop70)).expect("pop").style.box_style.opacity;
    eval(&mut p70, "document.getElementById('pop').focus();0");
    p70.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let op_focus = p70.paint_tree().find(layout_id(pop70)).expect("pop").style.box_style.opacity;
    eval(&mut p70, "document.getElementById('pop').blur();0");
    p70.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let op_blur = p70.paint_tree().find(layout_id(pop70)).expect("pop").style.box_style.opacity;
    assert!([op_before, op_text, op_focus, op_blur].into_iter().all(|o| (o - 0.5).abs() < 0.01),
        "clamped-out abspos preserved opacity 0.5 across text/focus/blur: {op_before} -> {op_text} -> {op_focus} -> {op_blur}");

    // 70c. Abspos starting at opacity:0 or 0.0001 under clamped-out opacity:0.5 ancestor changing to opacity:0.8 on :focus or animation paints 0.4 (Opus/Astra R23 #1, Astra R24 #1).
    for start_op in ["0", "0.0001"] {
        let html70c = format!("<!doctype html><style>body{{margin:0}}#cb{{position:relative;width:200px}}#clamp{{line-clamp:1;width:200px}}\
            #l1,#fade{{font-size:16px;line-height:20px}}#fade{{opacity:0.5}}\
            #pop{{position:absolute;top:40px;left:10px;width:60px;height:20px;z-index:1;opacity:{start_op}}}#pop:focus{{opacity:0.8}}\
            @keyframes f{{from{{opacity:{start_op}}}to{{opacity:0.8}}}}#pop.anim{{animation:f 100ms linear forwards}}</style>\
            <body><div id=cb><div id=clamp><div id=l1>visible line</div><div id=fade>clamped line<div id=pop tabindex=0>x</div></div></div></div></body>");
        let mut p70c = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p70c.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html70c }, &mut FixedTextMeasurer);
        p70c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        let pop70c = by_id(&p70c, "pop");
        eval(&mut p70c, "document.getElementById('pop').focus();0");
        p70c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        let op_f = p70c.paint_tree().find(layout_id(pop70c)).expect("pop").style.box_style.opacity;
        assert!((op_f - 0.4).abs() < 0.01, "focus opacity {start_op} -> 0.8 under clamped 0.5 painted 0.4, got {op_f}");
        eval(&mut p70c, "const e=document.getElementById('pop');e.blur();e.classList.add('anim');0");
        p70c.advance_time(Duration::from_millis(50), true, &mut FixedTextMeasurer);
        p70c.advance_time(Duration::from_millis(150), true, &mut FixedTextMeasurer);
        let op_a = p70c.paint_tree().find(layout_id(pop70c)).expect("pop").style.box_style.opacity;
        assert!((op_a - 0.4).abs() < 0.01, "anim opacity {start_op} -> 0.8 under clamped 0.5 painted 0.4, got {op_a}");
    }

    // 71. Rendered <legend> inside 300px <fieldset> shrinks 160 -> 40 when flow-root child shrinks (Astra R21 #3).
    let html71 = "<!doctype html><style>body{margin:0}fieldset{width:300px;padding:0;border:0;margin:0}\
        legend{padding:0}#fr{display:flow-root;height:30px}</style>\
        <body><fieldset><legend id=leg><div id=fr><div style='width:160px;height:20px'></div></div></legend></fieldset></body>";
    let mut p71 = PageSession::new(Size::new(320., 200.), RuntimeConfig::default());
    p71.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html71.into() }, &mut FixedTextMeasurer);
    p71.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p71, "Math.round(document.getElementById('leg').getBoundingClientRect().width)"), "160");
    assert_eq!(eval(&mut p71, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.cssText='width:40px;height:20px';fr.replaceChildren(n);Math.round(document.getElementById('leg').getBoundingClientRect().width)"), "40");

    // 72. Child iframe getComputedStyle preserves CAROUSEL_UA_CSS defaults on ::scroll-marker-group (Astra R21 #4).
    let html72 = "<!doctype html><body><iframe id=f srcdoc='<div id=s style=\"overflow:auto;scroll-marker-group:after\"></div>'></iframe></body>";
    let mut p72 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p72.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html72.into() }, &mut FixedTextMeasurer);
    p72.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p72, "const d=document.getElementById('f').contentDocument;getComputedStyle(d.getElementById('s'),'::scroll-marker-group').display"), "block");

    // 73. Flex column with two flex:1 1 auto; min-height:0 items redistributes free space (50/50 -> 65/35) when item 1 content grows to 50px (Opus/Astra R22 #1).
    let html73 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column;height:100px}\
        .it{width:120px;flex:1 1 auto;min-height:0}</style>\
        <body><div id=col><div id=a class=it><div style='height:20px'></div></div><div id=b class=it><div style='height:20px'></div></div></div></body>";
    let mut p73 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p73.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html73.into() }, &mut FixedTextMeasurer);
    p73.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p73, "Math.round(document.getElementById('b').getBoundingClientRect().top)"), "50");
    assert_eq!(eval(&mut p73, "const a=document.getElementById('a');const n=document.createElement('div');n.style.height='50px';a.replaceChildren(n);Math.round(document.getElementById('b').getBoundingClientRect().top)"), "65");
    assert_live_geometry_matches_full_layout(&mut p73, "column flex:1 1 auto growth redistribution");

    // 74. Shadow :host(:has(+ .peer:empty)) updates when sibling .peer gains a child (Astra R22 #3), AND unrelated shadow root does not disable fast focus path.
    let html74 = "<!doctype html><style>body{margin:0}</style>\
        <body><div id=h></div><div id=peer class=peer></div><script>\
        const sr=document.getElementById('h').attachShadow({mode:'open'});\
        sr.innerHTML='<style>:host{display:block;width:40px;height:20px}:host(:has(+ .peer:empty)){width:80px}</style>';</script></body>";
    let mut p74 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p74.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html74.into() }, &mut FixedTextMeasurer);
    p74.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p74, "Math.round(document.getElementById('h').getBoundingClientRect().width)"), "80");
    assert_eq!(eval(&mut p74, "document.getElementById('peer').appendChild(document.createElement('span'));Math.round(document.getElementById('h').getBoundingClientRect().width)"), "40");

    let html74b = "<!doctype html><style>body{margin:0}#q{width:120px;height:30px}#q:focus{border-color:blue}</style>\
        <body><div id=sh></div><textarea id=q>hi</textarea><p id=other>o</p><script>\
        const sr=document.getElementById('sh').attachShadow({mode:'open'});\
        sr.innerHTML='<style>.inner{color:red}</style><span class=inner>x</span>';</script></body>";
    let mut p74b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p74b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html74b.into() }, &mut FixedTextMeasurer);
    p74b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let other74b = by_id(&p74b, "other");
    let w74b = Witness::of(&p74b, other74b);
    eval(&mut p74b, "document.getElementById('q').focus();0");
    p74b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!w74b.restyled(&p74b), "unrelated shadow root without authored focus rules keeps fast focus path active");

    // 74c. Shadow :host(:is(.peer:empty + #h)) updates when preceding sibling .peer gains a child (Astra R23 #2).
    let html74c = "<!doctype html><style>body{margin:0}</style>\
        <body><div id=peer class=peer></div><div id=h></div><script>\
        const sr=document.getElementById('h').attachShadow({mode:'open'});\
        sr.innerHTML='<style>:host{display:block;width:40px;height:20px}:host(:is(.peer:empty + #h)){width:80px}</style>';</script></body>";
    let mut p74c = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p74c.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html74c.into() }, &mut FixedTextMeasurer);
    p74c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p74c, "Math.round(document.getElementById('h').getBoundingClientRect().width)"), "80");
    assert_eq!(eval(&mut p74c, "document.getElementById('peer').appendChild(document.createElement('span'));Math.round(document.getElementById('h').getBoundingClientRect().width)"), "40");

    // 75. Shadow @scope (:host(:focus)) prelude restyles .indicator when host is focused (Astra R23 #3).
    let html75 = "<!doctype html><style>body{margin:0}</style>\
        <body><div id=sh tabindex=0></div><script>\
        const sr=document.getElementById('sh').attachShadow({mode:'open'});\
        sr.innerHTML='<style>@scope (:host(:focus)){.indicator{color:rgb(255,0,0)}}</style><span id=ind class=indicator>x</span>';</script></body>";
    let mut p75 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p75.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html75.into() }, &mut FixedTextMeasurer);
    p75.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p75, "document.getElementById('sh').focus();0");
    p75.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let frags75: Vec<_> = p75.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
        .filter_map(|it| match it { LineItem::Text(t) if t.text == "x" => Some(t.color), _ => None }).collect();
    assert!(frags75.iter().any(|c| c.r == 255 && c.g == 0 && c.b == 0), "shadow @scope(:host(:focus)) turned indicator red: {frags75:?}");

    // 76. Changing child iframe <base href> and replacing inline <style> with identical text rebases url() to new base (Astra R23 #4).
    let html76 = "<!doctype html><body><iframe id=f srcdoc='<base href=\"https://t.test/a/\"><style id=st>#b{background-image:url(icon.png)}</style><div id=b></div>'></iframe></body>";
    let mut p76 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p76.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html76.into() }, &mut FixedTextMeasurer);
    p76.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p76, "const d=document.getElementById('f').contentDocument;d.querySelector('base').setAttribute('href','https://t.test/b/');\
        const old=d.getElementById('st');const nw=d.createElement('style');nw.textContent='#b{background-image:url(icon.png)}';old.replaceWith(nw);0");
    p76.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let iframe76 = by_id(&p76, "f");
    let frame_render = &p76.host.frames.by_iframe.get(&iframe76).expect("iframe").render;
    let urls76: Vec<String> = frame_render.styles.elements.values()
        .flat_map(|s| s.box_style.background_images.iter())
        .filter_map(|bg| match bg { makepad_web_css::BackgroundImage::Url(u) => Some(u.clone()), _ => None })
        .collect();
    assert!(urls76.iter().any(|u| u == "https://t.test/b/icon.png"), "iframe base change rebased identical inline sheet url(): {urls76:?}");

    // 77. Pressing an already-focused native button whose :active triggers a sibling's local relayout still paints pressed=true/false (Astra R24 #2).
    let html77 = "<!doctype html><style>body{margin:0}#b{width:80px;height:30px}\
        #panel{display:flow-root;width:120px;height:30px}#b:active + #panel{font-weight:700}</style>\
        <body><button id=b>Go</button><div id=panel>hi</div><p id=other>o</p></body>";
    let mut p77 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p77.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html77.into() }, &mut FixedTextMeasurer);
    p77.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p77, "document.getElementById('b').focus();0");
    p77.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let (b77, other77) = (by_id(&p77, "b"), by_id(&p77, "other"));
    let w77 = Witness::of(&p77, other77);
    let pt77 = crate::hover_fast::tests::center(&p77, b77);
    let btn_pressed = |p: &PageSession| {
        match &p.paint_tree().find(layout_id(b77)).expect("btn").content {
            makepad_web_layout::PaintContent::Form(makepad_web_types::FormControlKind::Button { pressed, .. }) => *pressed,
            other => panic!("expected native Button, got {other:?}"),
        }
    };
    p77.handle_command(PageCommand::Input(makepad_web_types::WebInputEvent::MouseDown { x: pt77.x, y: pt77.y, button: 0, clicks: 1 }), &mut FixedTextMeasurer);
    p77.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(btn_pressed(&p77), "button painted pressed=true while mouse is down alongside sibling local relayout");
    assert!(!w77.restyled(&p77) && !w77.relaid_out(&p77), "Scenario 77 stayed on fast :active + local relayout path");
    p77.handle_command(PageCommand::Input(makepad_web_types::WebInputEvent::MouseUp { x: pt77.x, y: pt77.y, button: 0 }), &mut FixedTextMeasurer);
    p77.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!btn_pressed(&p77), "button painted pressed=false after mouse up");

    // 78. Subpixel/large-coordinate vertical shifts match full layout bit-for-bit across both
    // auto-height and fixed-height parents (Astra R25 #1, R26 #1, R27 #1; Opus R27 Notes #1/#3/#4).
    for (label, parent_style, spacer_h) in [
        ("auto-0", "", 0usize),
        ("auto-262144", "", 262144usize),
        ("fixed-262144", "height:300000px", 262144usize),
    ] {
        let spacer = if spacer_h > 0 { format!("<div style='height:{spacer_h}px'></div>") } else { String::new() };
        let html78 = format!("<!doctype html><style>body{{margin:0}}#wrap{{{parent_style}}}#fr{{display:flow-root}}#sib{{height:20px}}</style>\
            <body><div id=wrap><div id=fr><div style='height:20px'></div></div>{spacer}<div id=sib></div></div></body>");
        let mut p78 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p78.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html78 }, &mut FixedTextMeasurer);
        p78.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        let w78 = Witness::of(&p78, by_id(&p78, "sib"));
        for step in 1..=128 {
            let h = 20.0 + (step as f64) / 128.0;
            eval(&mut p78, &format!("(()=>{{const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='{h}px';fr.replaceChildren(n);return fr.offsetHeight;}})()"));
        }
        let expected = 21.0 + spacer_h as f64;
        let y78: f64 = eval(&mut p78, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
        assert_eq!(y78, expected, "Scenario 78 ({label}): 128x 1/128px increments expected {expected}, got {y78}");
        if spacer_h == 0 {
            assert!(!w78.relaid_out(&p78), "Scenario 78 ({label}): exact grid 1/128px shifts stayed on fast path");
        }
        assert_live_geometry_matches_full_layout(&mut p78, &format!("Scenario 78 ({label}) 128x 1/128px"));
    }

    // 78b. Astra R27 Case 1: 262144px spacer + flow-root 20.453125px -> 20.484375px (dy=1/32px)
    // must match full layout's 262164.5px (not incremental 262164.46875px) under both auto and fixed parents,
    // plus a following border-collapse table with collapsed_edges.
    for (label, parent_style) in [("auto", ""), ("fixed", "height:300000px")] {
        let html78b = format!("<!doctype html><style>body{{margin:0}}#wrap{{{parent_style}}}#fr{{display:flow-root}}#sib{{height:20px}}\
            table{{border-collapse:collapse}}td{{border:1px solid #000;height:10px;padding:0}}</style>\
            <body><div id=wrap><div id=fr><div style='height:20.453125px'></div></div><div style='height:262144px'></div>\
            <div id=sib></div><table><tr><td></td></tr></table></div></body>");
        let mut p78b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p78b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html78b }, &mut FixedTextMeasurer);
        p78b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        eval(&mut p78b, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='20.484375px';fr.replaceChildren(n);fr.offsetHeight");
        let y78b: f64 = eval(&mut p78b, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
        assert_eq!(y78b, 262164.5, "Scenario 78b ({label}): expected exact 262164.5, got {y78b}");
        let spliced_edges: Vec<_> = p78b.paint_tree().nodes.iter().flat_map(|n| n.collapsed_edges.iter().map(|s| s.rect)).collect();
        assert!(!spliced_edges.is_empty(), "Scenario 78b ({label}): table emitted collapsed_edges");
        assert_live_geometry_matches_full_layout(&mut p78b, &format!("Scenario 78b ({label}) 262144px rounding tie"));
        let full_edges: Vec<_> = p78b.paint_tree().nodes.iter().flat_map(|n| n.collapsed_edges.iter().map(|s| s.rect)).collect();
        assert_eq!(spliced_edges, full_edges, "Scenario 78b ({label}): collapsed_edges rectangles match full layout bit-for-bit");
    }

    // 78c. Astra R27 Case 2: 16384px spacer + 512x +1.0009765625px increments from 20px
    // must reach exact full-layout 16916.5px (not 16916px from accumulated 1/1024px drift).
    for (label, parent_style) in [("auto", ""), ("fixed", "height:30000px")] {
        let html78c = format!("<!doctype html><style>body{{margin:0}}#wrap{{{parent_style}}}#fr{{display:flow-root}}#sib{{height:20px}}</style>\
            <body><div id=wrap><div id=fr><div style='height:20px'></div></div><div style='height:16384px'></div><div id=sib></div></div></body>");
        let mut p78c = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p78c.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html78c }, &mut FixedTextMeasurer);
        p78c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        eval(&mut p78c, "const fr=document.getElementById('fr');for(let i=1;i<=512;i++){const n=document.createElement('div');n.style.height=(20+i*1.0009765625)+'px';fr.replaceChildren(n);fr.offsetHeight;}0");
        let y78c: f64 = eval(&mut p78c, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
        assert_eq!(y78c, 16916.5, "Scenario 78c ({label}): expected exact 16916.5, got {y78c}");
        assert_live_geometry_matches_full_layout(&mut p78c, &format!("Scenario 78c ({label}) 512x 1.0009765625px"));
    }

    // 79. HTML-namespace element created with uppercase localName 'DIV' via createElementNS matches DIV:focus on fast path,
    // pinning parity with the cascade's case-insensitive type matcher (`selector_match.rs:267`) (Astra R25 #2).
    let html79 = "<!doctype html><style>body{margin:0}DIV{color:rgb(0,0,0)}DIV:focus{color:rgb(255,0,0)}</style>\
        <body><script>const d=document.createElementNS('http://www.w3.org/1999/xhtml','DIV');\
        d.id='up';d.setAttribute('tabindex','0');d.textContent='hi';document.body.appendChild(d);</script></body>";
    let mut p79 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p79.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html79.into() }, &mut FixedTextMeasurer);
    p79.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let text_color79 = |p: &PageSession| {
        p.paint_tree().nodes.iter().flat_map(|n| &n.lines).flat_map(|l| &l.items)
            .find_map(|it| match it { LineItem::Text(t) if t.text == "hi" => Some(t.color), _ => None }).expect("hi text")
    };
    eval(&mut p79, "document.getElementById('up').focus();0");
    p79.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let cf79 = text_color79(&p79);
    assert!(cf79.r == 255 && cf79.g == 0 && cf79.b == 0, "DIV:focus turned red: {cf79:?}");
    eval(&mut p79, "document.getElementById('up').blur();0");
    p79.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let cb79 = text_color79(&p79);
    assert!(cb79.r == 0 && cb79.g == 0 && cb79.b == 0, "DIV blur cleared red: {cb79:?}");

    // 80. Unclipped 1/128px overflow change across .5px boundary inside 20px scroller updates ancestor scrollHeight 20 -> 21 (Astra R26 #2).
    let html80 = "<!doctype html><style>body{margin:0}#sc{overflow:auto;width:120px;height:20px}\
        #fr{display:flow-root;height:20px;overflow:visible}</style>\
        <body><div id=sc><div id=fr><div style='height:20.4921875px'></div></div></div></body>";
    let mut p80 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p80.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html80.into() }, &mut FixedTextMeasurer);
    p80.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p80, "document.getElementById('sc').scrollHeight"), "20");
    assert_eq!(eval(&mut p80, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='20.5px';fr.replaceChildren(n);document.getElementById('sc').scrollHeight"), "21");

    // 81. Atomic-only line whose block strut font is off-grid (font-size:16.25px, line-height:20px)
    // shrinking preceding flow-root 2097152px -> 2097136px must land at exact 2097149.875px (Astra R28 #1).
    let html81 = "<!doctype html><style>body{margin:0}#fr{display:flow-root}\
        #blk{font-size:16.25px;line-height:20px}#ib{display:inline-block;width:10px;height:1px;vertical-align:baseline}</style>\
        <body><div id=fr><div style='height:2097152px'></div></div><div id=blk><span id=ib></span></div></body>";
    let mut p81 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p81.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html81.into() }, &mut FixedTextMeasurer);
    p81.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p81, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='2097136px';fr.replaceChildren(n);fr.offsetHeight");
    let y81: f64 = eval(&mut p81, "document.getElementById('ib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(y81, 2097149.875, "Scenario 81: atomic-only line landed at exact 2097149.875, got {y81}");
    assert_live_geometry_matches_full_layout(&mut p81, "Scenario 81 atomic-only strut font");

    // 82. Negative bottom margin clamping auto-height parent content height to zero keeps parent height
    // and following sibling top at exact 4px when child grows 20px -> 30px (Astra R28 #2).
    let html82 = "<!doctype html><style>body{margin:0}#p{display:flow-root;padding-bottom:4px}\
        #c{display:flow-root;margin-bottom:-50px}#sib{height:20px}</style>\
        <body><div id=p><div id=c><div style='height:20px'></div></div></div><div id=sib></div></body>";
    let mut p82 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p82.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html82.into() }, &mut FixedTextMeasurer);
    p82.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p82, "const c=document.getElementById('c');const n=document.createElement('div');n.style.height='30px';c.replaceChildren(n);c.offsetHeight");
    let ph82: f64 = eval(&mut p82, "document.getElementById('p').getBoundingClientRect().height").parse().unwrap();
    let sy82: f64 = eval(&mut p82, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(ph82, 4.0, "Scenario 82: clamped auto-height parent stayed 4px, got {ph82}");
    assert_eq!(sy82, 4.0, "Scenario 82: following sibling stayed at 4px, got {sy82}");
    assert_live_geometry_matches_full_layout(&mut p82, "Scenario 82 negative-margin zero clamp");

    // 83. Growing an empty flow-root before text inside a disc list item moves the ancestor's
    // outside marker down by exact 10px with the first baseline (Astra R28 #3).
    let html83 = "<!doctype html><style>body{margin:0;padding-left:40px}li{list-style-type:disc;font-size:20px;line-height:20px}\
        #fr{display:flow-root}</style><body><ul><li id=li><div id=fr><div style='height:20px'></div></div><div id=txt>hello</div></li></ul></body>";
    let mut p83 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p83.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html83.into() }, &mut FixedTextMeasurer);
    p83.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let li83 = by_id(&p83, "li");
    let marker_y_before = p83.paint_tree().find(layout_id(li83)).expect("li").marker.as_ref().expect("marker").rect.y;
    eval(&mut p83, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='30px';fr.replaceChildren(n);fr.offsetHeight");
    let marker_y_after = p83.paint_tree().find(layout_id(li83)).expect("li").marker.as_ref().expect("marker").rect.y;
    assert_eq!(marker_y_after, marker_y_before + 10.0, "Scenario 83: list-item marker moved down 10px: {marker_y_before} -> {marker_y_after}");
    assert_matches_full_layout(&mut p83, "Scenario 83 list-item ancestor marker");

    // 81b. ::first-line off-grid strut font on atomic-only line (#blk::first-line{font-size:16.25px})
    // shrinking preceding flow-root 2097152px -> 2097136px lands at exact 2097149.875px (Opus R29 #1, Astra R29 #3).
    let html81b = "<!doctype html><style>body{margin:0}#fr{display:flow-root}\
        #blk{font-size:20px;line-height:20px}#blk::first-line{font-size:16.25px}\
        #ib{display:inline-block;width:10px;height:1px;vertical-align:baseline}</style>\
        <body><div id=fr><div style='height:2097152px'></div></div><div id=blk><span id=ib></span></div></body>";
    let mut p81b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p81b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html81b.into() }, &mut FixedTextMeasurer);
    p81b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p81b, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='2097136px';fr.replaceChildren(n);fr.offsetHeight");
    let y81b: f64 = eval(&mut p81b, "document.getElementById('ib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(y81b, 2097149.875, "Scenario 81b: ::first-line atomic-only line landed at exact 2097149.875, got {y81b}");
    assert_live_geometry_matches_full_layout(&mut p81b, "Scenario 81b ::first-line strut font");

    // 81c. Following list item with off-grid ::marker line-height shrinking preceding flow-root
    // 2097152px -> 2097136px matches full layout's outside marker rect bit-for-bit (Astra R29 #3).
    let html81c = "<!doctype html><style>body{margin:0;padding-left:40px}#fr{display:flow-root}\
        li{list-style-type:disc;font-size:20px;line-height:20px}li::marker{line-height:20.25px}</style>\
        <body><div id=fr><div style='height:2097152px'></div></div><ul style='margin:0;padding:0'><li id=li><div style='height:20px'></div></li></ul></body>";
    let mut p81c = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p81c.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html81c.into() }, &mut FixedTextMeasurer);
    p81c.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p81c, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='2097136px';fr.replaceChildren(n);fr.offsetHeight");
    assert_matches_full_layout(&mut p81c, "Scenario 81c ::marker effective line-height");

    // 84. Column flex item with height:20px; flex:0 0 content grows past authored height when its
    // child flow-root grows 20px -> 60px, moving the next flex item to 60px (Astra R29 #1).
    let html84 = "<!doctype html><style>body{margin:0}#col{display:flex;flex-direction:column}\
        #item{width:120px;min-width:0;height:20px;flex:0 0 content}#fr{display:flow-root}#sib{height:20px}</style>\
        <body><div id=col><div id=item><div id=fr><div style='height:20px'></div></div></div><div id=sib></div></div></body>";
    let mut p84 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p84.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html84.into() }, &mut FixedTextMeasurer);
    p84.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p84, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='60px';fr.replaceChildren(n);fr.offsetHeight");
    let y84: f64 = eval(&mut p84, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(y84, 60.0, "Scenario 84: flex:0 0 content item grew and moved sibling to 60px, got {y84}");
    assert_live_geometry_matches_full_layout(&mut p84, "Scenario 84 column flex item stop condition");

    // 85. Block with padding:0% is NOT a margin fence: replacing its child with one having margin-top:10px
    // collapses through the block and moves the following sibling from 30px to 40px (Astra R29 #2).
    let html85 = "<!doctype html><style>body{margin:0}#sp{height:10px}#blk{padding:0%}#sib{height:20px}</style>\
        <body><div id=sp></div><div id=blk><div style='height:20px'></div></div><div id=sib></div></body>";
    let mut p85 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p85.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html85.into() }, &mut FixedTextMeasurer);
    p85.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p85, "document.getElementById('sib').getBoundingClientRect().top"), "30");
    eval(&mut p85, "const blk=document.getElementById('blk');const n=document.createElement('div');n.style.height='20px';n.style.marginTop='10px';blk.replaceChildren(n);blk.offsetHeight");
    let y85: f64 = eval(&mut p85, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(y85, 40.0, "Scenario 85: padding:0% margin collapse moved sibling from 30px to 40px, got {y85}");
    assert_live_geometry_matches_full_layout(&mut p85, "Scenario 85 zero-percent padding collapse");

    // 81d. Pseudo-element list item (`li::before{display:list-item}`) with off-grid line-height
    // alongside an on-grid `li::marker` matches full layout bit-for-bit (Opus R30 #1).
    let html81d = "<!doctype html><style>body{margin:0;padding-left:40px}#fr{display:flow-root}\
        li{list-style-type:none;font-size:20px;line-height:20px}li::marker{line-height:20px}\
        li::before{display:list-item;list-style-type:disc;content:'';height:20px;font-size:20px;line-height:20.25px}</style>\
        <body><div id=fr><div style='height:2097152px'></div></div><ul style='margin:0;padding:0'><li id=li></li></ul></body>";
    let mut p81d = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p81d.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html81d.into() }, &mut FixedTextMeasurer);
    p81d.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p81d, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='2097136px';fr.replaceChildren(n);fr.offsetHeight");
    assert_matches_full_layout(&mut p81d, "Scenario 81d ::before list-item strut");

    // 81e. Outside `list-style-image` with `list-style-type:none`, off-grid item line-height 20.25px,
    // and on-grid `li::marker{line-height:20px}` lands image marker top at exact 2097136.125px (Opus R30 #1, Astra R30 #2).
    let html81e = "<!doctype html><style>body{margin:0;padding-left:40px}#fr{display:flow-root}\
        li{list-style-type:none;list-style-image:url(m.png);font-size:20px;line-height:20.25px}li::marker{line-height:20px}</style>\
        <body><div id=fr><div style='height:2097152px'></div></div><ul style='margin:0;padding:0'><li id=li><div style='height:20px'></div></li></ul></body>";
    let mut p81e = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p81e.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html81e.into() }, &mut FixedTextMeasurer);
    let img_idx = *p81e.host.page.pictures.background_urls.get("https://t.test/m.png")
        .or_else(|| p81e.host.page.pictures.background_urls.get("m.png"))
        .expect("list-style-image URL registered");
    p81e.host.page.pictures.states[img_idx] = crate::tree_build::ImageState::Raster {
        handle: makepad_web_types::ImageHandle(1),
        size: Size::new(16.0, 16.0),
    };
    p81e.host.dirty.style = true;
    p81e.host.dirty.layout = true;
    p81e.host.flush_layout(&mut FixedTextMeasurer);
    let li81e = by_id(&p81e, "li");
    assert!(
        p81e.paint_tree().find(layout_id(li81e)).expect("li").marker_image.is_some(),
        "Scenario 81e setup: marker_image loaded (style={:?}, marker={:?}, bg_urls={:?}, state={:?})",
        p81e.host.styles.elements.get(&li81e).map(|s| (&s.box_style.display, s.inherited.ext.as_ref().and_then(|e| e.extra(makepad_web_css::PropId::ListStyleImage)))),
        p81e.host.styles.marker.get(&li81e).map(|m| &m.box_style.content),
        p81e.host.page.pictures.background_urls,
        p81e.host.page.pictures.states[img_idx],
    );
    eval(&mut p81e, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='2097136px';fr.replaceChildren(n);fr.offsetHeight");
    let img_y = p81e.paint_tree().find(layout_id(li81e)).expect("li").marker_image.expect("marker_image").1.y;
    assert_eq!(img_y, 2097136.125, "Scenario 81e: marker_image top landed at exact 2097136.125, got {img_y}");
    assert_matches_full_layout(&mut p81e, "Scenario 81e outside list-style-image strut");

    // 86. Block at y=2097152 with padding-top:0.3125px, padding-bottom:0px, and 20.09375px child:
    // large-coordinate rounding of padding_box/content_box bottom must NOT create a fake bottom fence (Astra R30 #1).
    let html86 = "<!doctype html><style>body{margin:0}#sp{height:2097152px}#blk{padding-top:0.3125px;padding-bottom:0px}#sib{height:20px}</style>\
        <body><div id=sp></div><div id=blk><div style='height:20.09375px'></div></div><div id=sib></div></body>";
    let mut p86 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p86.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html86.into() }, &mut FixedTextMeasurer);
    p86.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p86, "const blk=document.getElementById('blk');const n=document.createElement('div');n.style.height='20.09375px';n.style.marginBottom='10px';blk.replaceChildren(n);blk.offsetHeight");
    let y86: f64 = eval(&mut p86, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(y86, 2097182.5, "Scenario 86: zero bottom padding allowed margin-bottom:10px collapse to 2097182.5, got {y86}");
    assert_live_geometry_matches_full_layout(&mut p86, "Scenario 86 large-y zero bottom padding fence");

    // 87. Changing a 20px block's height to auto keeps its height 20px but allows its child's
    // margin-bottom:-10px to collapse through, moving the following sibling from 20px to 10px (Astra R30 #3).
    let html87 = "<!doctype html><style>body{margin:0}#blk{height:20px}#ch{height:20px;margin-bottom:-10px}#sib{height:20px}</style>\
        <body><div id=blk><div id=ch></div></div><div id=sib></div></body>";
    let mut p87 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p87.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html87.into() }, &mut FixedTextMeasurer);
    p87.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p87, "document.getElementById('sib').getBoundingClientRect().top"), "20");
    eval(&mut p87, "document.getElementById('blk').style.height='auto';document.getElementById('blk').offsetHeight");
    let y87: f64 = eval(&mut p87, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(y87, 10.0, "Scenario 87: height:20px->auto collapsed child margin-bottom:-10px to 10px, got {y87}");
    assert_live_geometry_matches_full_layout(&mut p87, "Scenario 87 same-height margin collapse change");

    // 88. Empty 0x0 block at margin-left:1000px before a growing flow-root must NOT expand
    // content_size.width from 300 to 1000 during incremental overflow refresh (Astra R30 #4).
    let html88 = "<!doctype html><style>body{margin:0}#empty{width:0;height:0;margin-left:1000px}#fr{display:flow-root}</style>\
        <body><div id=empty></div><div id=fr><div style='height:20px'></div></div></body>";
    let mut p88 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p88.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html88.into() }, &mut FixedTextMeasurer);
    p88.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p88.paint_tree().content_size.width, 300.0);
    eval(&mut p88, "const fr=document.getElementById('fr');const n=document.createElement('div');n.style.height='40px';fr.replaceChildren(n);fr.offsetHeight");
    assert_eq!(p88.paint_tree().content_size.width, 300.0, "Scenario 88: 0x0 block at x=1000 kept content_size.width=300");
    assert_live_geometry_matches_full_layout(&mut p88, "Scenario 88 empty-rect overflow union");

    // 89a. Enabling column-count:2 or line-clamp:2 on a non-isolated block establishes a new BFC,
    // stopping its child's margin-top:10px from collapsing out (Opus R31 #A).
    for (label, js_edit) in [
        ("column-count", "document.getElementById('d').style.columnCount='2';document.getElementById('d').offsetTop"),
        ("line-clamp", "document.getElementById('d').style.lineClamp='2';document.getElementById('d').offsetTop"),
    ] {
        let html89a = "<!doctype html><style>body{margin:0}#p{padding-top:1px}#d{height:20px}#e{height:5px;margin-top:10px}#sib{height:20px}</style>\
            <body><div id=p><div id=d><div id=e></div></div><div id=sib></div></div></body>";
        let mut p89a = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
        p89a.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html89a.into() }, &mut FixedTextMeasurer);
        p89a.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(eval(&mut p89a, "document.getElementById('sib').getBoundingClientRect().top"), "31");
        eval(&mut p89a, js_edit);
        let d_top: f64 = eval(&mut p89a, "document.getElementById('d').getBoundingClientRect().top").parse().unwrap();
        let sib_top: f64 = eval(&mut p89a, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
        assert_eq!(d_top, 1.0, "Scenario 89a ({label}): #d moved from 11 to 1, got {d_top}");
        assert_eq!(sib_top, 21.0, "Scenario 89a ({label}): #sib moved from 31 to 21, got {sib_top}");
        assert_live_geometry_matches_full_layout(&mut p89a, &format!("Scenario 89a ({label}) new BFC"));
    }

    // 89b. Switching a markerless list-item to `display: flow-root list-item` establishes a BFC,
    // moving the item from 20px to 10px and following sibling from 60px to 50px (Opus R31 #A, Astra R31 #3).
    let html89b = "<!doctype html><style>body{margin:0}#sp{height:10px}\
        #li{display:list-item;list-style-type:none;height:40px}#li.fr{display:flow-root list-item}\
        #e{height:10px;margin-top:10px}#sib{height:20px}</style>\
        <body><div id=sp></div><div id=li><div id=e></div></div><div id=sib></div></body>";
    let mut p89b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p89b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html89b.into() }, &mut FixedTextMeasurer);
    p89b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p89b, "document.getElementById('sib').getBoundingClientRect().top"), "60");
    eval(&mut p89b, "document.getElementById('li').className='fr';document.getElementById('li').offsetTop");
    let li_top: f64 = eval(&mut p89b, "document.getElementById('li').getBoundingClientRect().top").parse().unwrap();
    let sib89b: f64 = eval(&mut p89b, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(li_top, 10.0, "Scenario 89b: flow-root list-item moved from 20 to 10, got {li_top}");
    assert_eq!(sib89b, 50.0, "Scenario 89b: sibling moved from 60 to 50, got {sib89b}");
    assert_live_geometry_matches_full_layout(&mut p89b, "Scenario 89b flow-root list-item BFC");

    // 90a. Font-size change widening a 10em descendant increases its child's collapsing margin-bottom:10%
    // from 10px to 20px, moving following sibling from 31px to 41px (Opus R31 #B).
    let html90a = "<!doctype html><style>body{margin:0}#p{padding-top:1px}#c{font-size:10px}\
        #d{width:10em}#e{height:20px;margin-bottom:10%}#sib{height:20px}</style>\
        <body><div id=p><div id=c><div id=d><div id=e></div></div></div><div id=sib></div></div></body>";
    let mut p90a = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p90a.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html90a.into() }, &mut FixedTextMeasurer);
    p90a.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p90a, "document.getElementById('sib').getBoundingClientRect().top"), "31");
    eval(&mut p90a, "document.getElementById('c').style.fontSize='20px';document.getElementById('c').offsetHeight");
    let sib90a: f64 = eval(&mut p90a, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(sib90a, 41.0, "Scenario 90a: widened 10em child grew 10% margin to move #sib to 41, got {sib90a}");
    assert_live_geometry_matches_full_layout(&mut p90a, "Scenario 90a em-widened percent margin");

    // 90b. Class toggle changing outer 300px->auto and inner 100px->200px increases child's collapsing
    // margin-bottom:10% from 10px to 20px, moving following sibling from 30px to 40px (Astra R31 #2).
    let html90b = "<!doctype html><style>body{margin:0}#p{width:300px}#o{width:300px}#o.w{width:auto}\
        #i{width:100px}#o.w #i{width:200px}#e{height:20px;margin-bottom:10%}#sib{height:20px}</style>\
        <body><div id=p><div id=o><div id=i><div id=e></div></div></div><div id=sib></div></div></body>";
    let mut p90b = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p90b.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html90b.into() }, &mut FixedTextMeasurer);
    p90b.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(eval(&mut p90b, "document.getElementById('sib').getBoundingClientRect().top"), "30");
    eval(&mut p90b, "document.getElementById('o').className='w';document.getElementById('o').offsetHeight");
    let sib90b: f64 = eval(&mut p90b, "document.getElementById('sib').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(sib90b, 40.0, "Scenario 90b: inner width 100->200 grew 10% margin to move #sib to 40, got {sib90b}");
    assert_live_geometry_matches_full_layout(&mut p90b, "Scenario 90b inner-width percent margin");

    // 91. Parent with width:100.1875px and padding-right:2097152px reconstructs rounded content_box.width;
    // child's padding-top:calc(100% - 100.1875px) resolves to 0 in full layout and must NOT fence margin-top:10px (Astra R31 #1).
    let html91 = "<!doctype html><style>body{margin:0}#par{width:100.1875px;padding-right:2097152px;padding-top:1px}\
        #cand{box-sizing:border-box;height:40px;padding-top:calc(100% - 100.1875px);padding-bottom:4px}</style>\
        <body><div id=par><div id=cand><div style='height:20px'></div></div></div></body>";
    let mut p91 = PageSession::new(Size::new(300., 200.), RuntimeConfig::default());
    p91.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html91.into() }, &mut FixedTextMeasurer);
    p91.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let top91_before: f64 = eval(&mut p91, "document.getElementById('cand').getBoundingClientRect().top").parse().unwrap();
    eval(&mut p91, "const c=document.getElementById('cand');const n=document.createElement('div');n.style.height='20px';n.style.marginTop='10px';c.replaceChildren(n);c.offsetTop");
    let top91_after: f64 = eval(&mut p91, "document.getElementById('cand').getBoundingClientRect().top").parse().unwrap();
    assert_eq!(top91_after, top91_before + 10.0, "Scenario 91: calc(100%-100.1875px) zero top padding allowed margin-top:10px collapse: {top91_before} -> {top91_after}");
    assert_live_geometry_matches_full_layout(&mut p91, "Scenario 91 rounded cb_width calc padding fence");

    // 92. Moving an in-flow sibling under #fr and making it position:absolute in one batch must record
    // it in out_of_flow_nodes so subsequently removing it from #fr removes its paint box (Astra R31 #4, Opus R31 Note).
    let html92 = "<!doctype html><style>body{margin:0}#outer{position:relative;width:200px;height:200px}\
        #fr{display:flow-root;width:100px;height:50px}#abs{width:40px;height:40px}</style>\
        <body><div id=outer><div id=fr></div><div id=abs></div></div></body>";
    let mut p92 = PageSession::new(Size::new(300., 300.), RuntimeConfig::default());
    p92.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/".into(), html: html92.into() }, &mut FixedTextMeasurer);
    p92.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    eval(&mut p92, "const fr=document.getElementById('fr'),abs=document.getElementById('abs');\
        abs.style.cssText='position:absolute;left:120px;top:120px;width:40px;height:40px';fr.appendChild(abs);fr.offsetHeight");
    assert_eq!(eval(&mut p92, "document.elementFromPoint(130,130)?.id || ''"), "abs", "Scenario 92: moved abspos box hit-tests at (130,130)");
    eval(&mut p92, "document.getElementById('abs').remove();document.getElementById('fr').offsetHeight");
    assert_ne!(eval(&mut p92, "document.elementFromPoint(130,130)?.id || ''"), "abs", "Scenario 92: removed newly-abspos box is gone");
    assert_live_geometry_matches_full_layout(&mut p92, "Scenario 92 newly-abspos remap out_of_flow_nodes");
}
