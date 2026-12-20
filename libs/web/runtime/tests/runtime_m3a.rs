//! Offline documents exercised through the same load, input and JavaScript
//! entry points as a browser tab.
#![forbid(unsafe_code)]

use makepad_web_css::{AlignItems, AlignSelf, BorderCollapse, GridLine, JustifyItems, JustifySelf, TextAlign, VerticalAlign};
use makepad_web_dom::NodeId;
use makepad_web_layout::{LayoutNodeId, LineItem, PaintNode};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayItem, FixedTextMeasurer, PageCommand, PageEvent, Point, Rect, Size, WebInputEvent};
use std::num::NonZeroU32;
use std::time::Instant;

fn load(html: &str) -> PageSession {
    let mut page = PageSession::new(Size::new(800.0, 600.0), RuntimeConfig::default());
    page.handle_command(PageCommand::LoadHtml {
        base_url: "https://page.test/".into(),
        html: html.into(),
    }, &mut FixedTextMeasurer);
    assert_eq!(page.stats().js_errors, 0, "document scripts");
    page
}

fn input(page: &mut PageSession, event: WebInputEvent) {
    page.handle_command(PageCommand::Input(event), &mut FixedTextMeasurer);
}

fn eval(page: &mut PageSession, source: &str) -> String {
    let events = page.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    for e in events {
        if let RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) = e {
            assert!(ok, "evaluating {source}: {value}");
            return value;
        }
    }
    panic!("missing result for {source}")
}

fn node<'a>(page: &'a PageSession, id: &str) -> &'a PaintNode {
    let doc = NodeId(NonZeroU32::new(1).unwrap());
    let dom_id = page.dom().get_element_by_id(doc, id).unwrap_or_else(|| panic!("missing element #{id}"));
    page.paint_tree().find(LayoutNodeId(dom_id.0.get())).unwrap_or_else(|| panic!("missing box for #{id}"))
}

fn bcr(page: &mut PageSession, id: &str) -> Rect {
    let js = format!("(()=>{{let r=document.getElementById('{id}').getBoundingClientRect();return [r.x,r.y,r.width,r.height].join(',')}})()");
    let value = eval(page, &js);
    let coords: Vec<f32> = value.split(',').map(|s| s.parse().unwrap()).collect();
    Rect::new(coords[0], coords[1], coords[2], coords[3])
}

fn near(actual: f32, expected: f32, what: &str) {
    assert!((actual - expected).abs() < 0.1, "{what}: got {actual}, expected {expected}");
}

fn check_rect(actual: Rect, expected: Rect, what: &str) {
    for (got, want) in [(actual.x, expected.x), (actual.y, expected.y),
                         (actual.width, expected.width), (actual.height, expected.height)] {
        assert!((got - want).abs() < 0.1, "{what}: got {actual:?}, expected {expected:?}");
    }
}

fn click(page: &mut PageSession, x: f32, y: f32) {
    input(page, WebInputEvent::MouseMove { x, y });
    input(page, WebInputEvent::MouseDown { x, y, button: 0, clicks: 1 });
    input(page, WebInputEvent::MouseUp { x, y, button: 0 });
}

fn has_matrix(page: &PageSession, expected: [f32; 6]) -> bool {
    page.display_list().unwrap().items.iter().any(|item| match item {
        DisplayItem::PushTransform(m) => m.iter().zip(expected).all(|(a, b)| (*a - b).abs() < 0.001),
        _ => false,
    })
}

#[test]
fn hacker_news_table_layout_and_presentational_hints() {
    let mut p = load(r##"<!doctype html><style>body{margin:0}</style><body>
      <table id=news width="85%" align=center bgcolor="#f6f6ef" cellpadding=0 cellspacing=0 border=0>
      <tbody><tr><td id=rank align=right valign=top>1.</td><td id=vote>▲</td>
      <td id=title><a id=story href="#discussion">A browser in Rust</a></td></tr>
      <tr><td colspan=3><table cellpadding=6><tr><td id=padded>
      <table cellpadding=0><tr><td id=nested>Comments</td></tr></table>
      </td></tr></table></td></tr></tbody></table><div id=discussion>Discussion</div>"##);
    let news = node(&p, "news");
    near(news.border_box.x, 60.0, "85% table centered");
    near(news.border_box.width, 680.0, "percentage hint resolved against viewport");
    assert_eq!(news.style.box_style.paint.background_color, Color::rgb(246, 246, 239));
    let rank = node(&p, "rank");
    let vote = node(&p, "vote");
    let title = node(&p, "title");
    assert_eq!(rank.style.inherited.text_align, TextAlign::Right);
    assert_eq!(rank.style.box_style.misc.vertical_align, VerticalAlign::Top);
    near(rank.border_box.x, news.content_box.x, "outer border spacing zero");
    near(rank.border_box.right(), vote.border_box.x, "rank followed by vote");
    near(vote.border_box.right(), title.border_box.x, "vote followed by title");
    near(rank.border_box.y, title.border_box.y, "cells share their row");
    for (id, padding) in [("padded", 6.0), ("nested", 0.0)] {
        let n = node(&p, id);
        near(n.content_box.x - n.padding_box.x, padding, "nearest table supplies cellpadding");
    }
    eval(&mut p, "document.getElementById('news').setAttribute('cellpadding','9')");
    let rank = node(&p, "rank");
    near(rank.content_box.x - rank.padding_box.x, 9.0, "DOM mutation updates a table hint");
    let nested = node(&p, "nested");
    near(nested.content_box.x - nested.padding_box.x, 0.0, "nested table keeps its own hint");
    let link = bcr(&mut p, "story");
    assert!(link.width > 0.0 && link.height > 0.0);
    click(&mut p, link.x + link.width * 0.5, link.y + link.height * 0.5);
    assert_eq!(p.url(), "https://page.test/#discussion", "title link under pointer");
}

#[test]
fn wikipedia_infobox_float_and_data_table() {
    let paragraph = "An article explains this example. ".repeat(45);
    let p = load(&format!(r#"<style>body,p{{margin:0}} #info{{float:right;width:260px;border-collapse:collapse}}
        th,td{{height:26px}} article{{line-height:20px}} footer{{clear:both}}</style><body>
        <article><table id=info><tr><th id=heading colspan=2>Infobox</th></tr>
        <tr><td id=key>Name</td><td id=value>Example</td></tr><tr><td>Topic</td><td>Layout</td></tr>
        </table><p id=prose>{paragraph}</p><footer id=end>References</footer></article>"#));
    let info = node(&p, "info").border_box;
    near(info.x, 540.0, "right float position");
    near(info.width, 260.0, "infobox width");
    let heading = node(&p, "heading").border_box;
    near(heading.x, node(&p, "key").border_box.x, "spanning header start");
    near(heading.right(), node(&p, "value").border_box.right(), "spanning header end");
    let mut beside = false;
    let mut below = false;
    for line in &node(&p, "prose").lines {
        for item in &line.items {
            if let LineItem::Text(run) = item {
                if run.rect.y < info.bottom() && run.rect.bottom() > info.y {
                    assert!(run.rect.right() <= info.x + 0.1, "text {:?} overlaps infobox {info:?}", run.rect);
                    beside = true;
                } else if run.rect.y >= info.bottom() && run.rect.right() > info.x + 10.0 {
                    below = true;
                }
            }
        }
    }
    assert!(beside && below, "article uses the short lines beside and the full width below the float");
    assert!(node(&p, "end").border_box.y >= info.bottom(), "footer clears the infobox");
}

#[test]
fn github_grid_shell_and_markdown_table() {
    let mut p = load(r#"<style>body{margin:0}#shell{display:grid;grid-template-columns:280px 1fr;gap:16px}
        header{grid-column:1/-1}table{width:100%;border-collapse:collapse}</style><body>
        <div id=shell><header id=banner>Repository</header><aside id=side>Files</aside><main id=main>
        <table id=data><thead><tr><th id=key>Key</th><th id=value>Value</th></tr></thead>
        <tbody><tr><td id=left>License</td><td id=right>MIT</td></tr></tbody></table></main></div>"#);
    near(node(&p, "banner").border_box.width, 800.0, "header spans both columns");
    near(node(&p, "side").border_box.x, 0.0, "sidebar left");
    near(node(&p, "side").border_box.width, 280.0, "sidebar track");
    let main = node(&p, "main").border_box;
    near(main.x, 296.0, "gap before main column");
    near(main.right(), 800.0, "remaining width reaches viewport edge");
    assert_eq!(node(&p, "data").style.inherited.border_collapse, BorderCollapse::Collapse);
    near(node(&p, "key").border_box.x, node(&p, "left").border_box.x, "first table column aligns");
    near(node(&p, "value").border_box.x, node(&p, "right").border_box.x, "second table column aligns");
    near(node(&p, "left").border_box.right(), node(&p, "right").border_box.x, "collapsed table has no spacing");
    eval(&mut p, "document.getElementById('shell').style.setProperty('grid-template-columns','200px 1fr')");
    near(bcr(&mut p, "main").x, 216.0, "DOM style mutation reflows the grid");
    near(node(&p, "right").border_box.right(), 800.0, "nested table tracks resized main");
}

#[test]
fn interactive_sim_grid_shell_layout() {
    let mut p = load(r#"<style>body{margin:0}#sim{display:grid;height:600px;grid-template-columns:300px 1fr;
        grid-template-rows:48px 1fr}#tools{grid-column:1/-1}canvas{display:block;width:100%;height:100%}</style><body>
        <div id=sim><header id=tools>Simulate</header><aside id=controls>Controls</aside><canvas id=plot></canvas></div>"#);
    check_rect(bcr(&mut p, "tools"), Rect::new(0.0, 0.0, 800.0, 48.0), "toolbar");
    check_rect(bcr(&mut p, "controls"), Rect::new(0.0, 48.0, 300.0, 552.0), "controls");
    check_rect(bcr(&mut p, "plot"), Rect::new(300.0, 48.0, 500.0, 552.0), "canvas DOM rectangle");
}

#[test]
fn grid_replaced_normal_vs_stretch() {
    let mut p = load(r#"<style>body{margin:0}#grid{display:grid;grid-template-columns:500px;grid-template-rows:552px}
        .stretch{justify-items:stretch;align-items:stretch}</style><body><div id=grid><canvas id=plot></canvas></div>"#);
    check_rect(bcr(&mut p, "plot"), Rect::new(0.0, 0.0, 300.0, 150.0), "normal keeps the canvas's natural size");
    eval(&mut p, "document.getElementById('grid').setAttribute('class','stretch')");
    check_rect(bcr(&mut p, "plot"), Rect::new(0.0, 0.0, 500.0, 552.0), "explicit stretch fills the grid area");
    assert_eq!(node(&p, "plot").intrinsic_size(), Some(Size::new(300.0, 150.0)), "stretch preserves the natural size");
}

#[test]
fn sticky_header_paint_hittest_and_bcr_on_scroll() {
    let mut p = load(r#"<style>body{margin:0}section{height:1200px}header{position:sticky;top:0;height:80px}
        button{display:block;width:60px;height:30px}footer{height:700px}</style>
        <body><section><header id=bar><button id=act onclick="clicks++">Open</button></header></section>
        <footer></footer><script>var clicks=0;</script>"#);
    input(&mut p, WebInputEvent::Wheel { x: 700.0, y: 450.0, dx: 0.0, dy: 300.0 });
    near(p.paint_tree().viewport_scroll.y, 300.0, "viewport scrolled");
    near(bcr(&mut p, "bar").y, 0.0, "viewport sticky top");
    assert!(has_matrix(&p, [1.0, 0.0, 0.0, 1.0, 0.0, 300.0]), "sticky offset reached display list");
    click(&mut p, 20.0, 10.0);
    assert_eq!(eval(&mut p, "clicks"), "1", "hit targets the sticky button");
    input(&mut p, WebInputEvent::Wheel { x: 700.0, y: 450.0, dx: 0.0, dy: 850.0 });
    near(p.paint_tree().viewport_scroll.y, 1150.0, "viewport reaches end of section");
    near(bcr(&mut p, "bar").y, -30.0, "header stops at the section bottom");
}

#[test]
fn sticky_inside_overflow_scroll_container() {
    let mut p = load(r#"<style>body{margin:0}#box{margin:25px;height:200px;overflow-y:auto}
        #section{height:700px;overflow-x:clip}#pin{position:sticky;top:5px;height:30px}</style><body>
        <div id=box><div id=section><div id=pin>Pinned</div></div></div>"#);
    assert_eq!(eval(&mut p, "var box=document.getElementById('box');box.scrollTop=120;box.scrollTop"), "120");
    let scrollport = node(&p, "box").padding_box;
    near(bcr(&mut p, "pin").y, scrollport.y + 5.0, "sticky uses the scrollport above the clipped section");
    assert_eq!(p.paint_tree().viewport_scroll, Point::ZERO, "scrolling the element leaves the page in place");
}

#[test]
fn css_2d_transform_translate_scale_rotate_paint_and_hittest() {
    let mut p = load(r#"<style>body{margin:0}button{position:absolute;width:80px;height:20px;
        border:0;padding:0;transform-origin:0 0}#t{left:10px;top:10px;transform:translate(100px,50px)}
        #s{left:200px;top:40px;transform:scale(2)}#r{left:420px;top:100px;transform:rotate(90deg)}
        #z{left:560px;top:90px;transform:scale(0)}#k{left:400px;top:230px;transform:skewX(45deg)}</style>
        <body><button id=t>T</button><button id=s>S</button><button id=r>R</button>
        <button id=z>Z</button><button id=k>K</button><script>var seen=[];
        document.body.addEventListener('click',e=>{if(e.target.tagName==='BUTTON')seen.push(e.target.id)});</script>"#);
    for (id, m, expected) in [
        ("t", [1.0, 0.0, 0.0, 1.0, 100.0, 50.0], Rect::new(110.0, 60.0, 80.0, 20.0)),
        ("s", [2.0, 0.0, 0.0, 2.0, -200.0, -40.0], Rect::new(200.0, 40.0, 160.0, 40.0)),
        ("r", [0.0, 1.0, -1.0, 0.0, 520.0, -320.0], Rect::new(400.0, 100.0, 20.0, 80.0)),
        ("z", [0.0, 0.0, 0.0, 0.0, 560.0, 90.0], Rect::new(560.0, 90.0, 0.0, 0.0)),
        ("k", [1.0, 0.0, 1.0, 1.0, -230.0, 0.0], Rect::new(400.0, 230.0, 100.0, 20.0)),
    ] {
        assert!(has_matrix(&p, m), "{id} document-space matrix {m:?}");
        check_rect(bcr(&mut p, id), expected, id);
    }
    for (x, y) in [(150.0, 70.0), (350.0, 72.0), (410.0, 170.0), (490.0, 247.0)] {
        click(&mut p, x, y);
    }
    assert_eq!(eval(&mut p, "seen.join()"), "t,s,r,k", "transformed button coordinates dispatch clicks");
    // Old translate/rotate positions, collapsed point, and the empty corner of the skewed AABB.
    for (x, y) in [(20.0, 15.0), (490.0, 110.0), (560.0, 90.0), (401.0, 248.0)] {
        click(&mut p, x, y);
    }
    assert_eq!(eval(&mut p, "seen.join()"), "t,s,r,k", "inverse geometry excludes all four misses");
}

#[test]
fn css_grid_and_table_with_var_and_media_queries() {
    let mut p = load(r#"<style>body{margin:0}#grid{--gap:12px;display:grid;grid-template-columns:repeat(3,1fr);
        gap:var(--gap)}#grid>div{height:40px}table{width:100%;border-spacing:0}
        @media(max-width:600px){#grid{grid-template-columns:1fr}}</style>
        <body><div id=grid><div id=a>A</div><div id=b>B</div><div id=c>
        <table id=t><tr><td>Cell</td></tr></table></div></div>"#);
    let col = (800.0 - 24.0) / 3.0;
    for (i, id) in ["a", "b", "c"].iter().enumerate() {
        check_rect(node(&p, id).border_box, Rect::new(i as f32 * (col + 12.0), 0.0, col, 40.0), "wide grid");
    }
    input(&mut p, WebInputEvent::Resize { width: 540.0, height: 600.0, dpi: 1.0 });
    for (i, id) in ["a", "b", "c"].iter().enumerate() {
        check_rect(node(&p, id).border_box, Rect::new(0.0, i as f32 * 52.0, 540.0, 40.0), "narrow grid");
    }
    near(node(&p, "t").border_box.width, 540.0, "table responds to grid/media reflow");
}

#[test]
fn css_shorthand_split_regression_and_cascade_parity() {
    let p = load(r#"<style>body{margin:0}.grid{--gap:7px;--edge:2px solid red;display:grid;
        grid-template-columns:repeat(3,100px);grid-template-rows:repeat(2,50px);gap:var(--gap);
        place-items:center start}.item{grid-area:1 / 1 / 3 / 4;grid-column:2 / 4!important;
        grid-row:2 / 3;place-self:end center;border:var(--edge);background:#123456;
        font:italic bold 16px/20px serif;box-shadow:2px 3px 4px red;
        transform:translateX(10%);transform-origin:right top} table{border-spacing:3px 5px}
        .flex{display:flex}.flex span{flex:2 0 15px}</style>
        <body><div id=g class=grid><div id=i class=item style="grid-column:1/2">Item</div></div>
        <div class=flex><span id=f>F</span></div><table><tr><td id=c>C</td></tr></table>"#);
    let g = node(&p, "g");
    let i = node(&p, "i");
    let s = &i.style.box_style;
    assert_eq!((g.style.box_style.align_items, g.style.box_style.grid.justify_items), (AlignItems::Center, JustifyItems::Start));
    assert_eq!((s.align_self, s.grid.justify_self), (AlignSelf::FlexEnd, JustifySelf::Center));
    assert_eq!((&s.grid.grid_column_start, &s.grid.grid_column_end), (&GridLine::Line(2), &GridLine::Line(4)), "important column wins");
    assert_eq!((&s.grid.grid_row_start, &s.grid.grid_row_end), (&GridLine::Line(2), &GridLine::Line(3)), "row overrides area");
    near(g.style.box_style.limits.column_gap.resolve(0.0), 7.0, "custom property in shorthand");
    assert_eq!(s.paint.background_color, Color::rgb(18, 52, 86));
    assert_eq!(s.paint.border_color, [Color::rgb(255, 0, 0); 4]);
    near(s.border_width.top, 2.0, "border width");
    assert_eq!(i.style.inherited.font_weight, 700);
    assert!(i.style.inherited.font_italic);
    assert_eq!(i.style.inherited.font().family_names().collect::<Vec<_>>(), ["serif"]);
    let shadow = &s.paint.box_shadow[0];
    assert_eq!((shadow.offset_x, shadow.offset_y, shadow.blur), (2.0, 3.0, 4.0));
    near(s.fx.transform_origin.x.resolve(100.0), 100.0, "right origin");
    near(s.fx.transform_origin.y.resolve(100.0), 0.0, "top origin");
    assert!(has_matrix(&p, [1.0, 0.0, 0.0, 1.0, i.border_box.width * 0.1, 0.0]));
    let flex = &node(&p, "f").style.box_style;
    assert_eq!((flex.limits.flex_grow, flex.limits.flex_shrink, flex.limits.flex_basis.resolve(0.0)), (2.0, 0.0, Some(15.0)));
    let inherited = &node(&p, "c").style.inherited;
    assert_eq!((inherited.border_spacing_h, inherited.border_spacing_v), (3.0, 5.0));
}

#[test]
fn hostile_grid_table_float_and_singular_transform_safety() {
    let floats = "<i></i>".repeat(2999);
    let html = format!(r#"<style>body{{margin:0}} #grid{{display:grid;grid-template-columns:repeat(999999,1fr)}}
        #edge{{grid-column:999999 / span 999999;height:8px}}#shelf{{display:flow-root}}
        i{{float:left;width:1px;height:1px}}#clear{{clear:both;height:10px}}
        #invalid{{transform:matrix(0,0,0,0,NaN,Infinity)}}#zero{{transform:scale(0)}}</style>
        <body><div id=grid><div id=edge>Edge</div></div>
        <table bgcolor="red; }} * {{ display:none"><tr><td id=span colspan=99999 rowspan=99999>Cell</td></tr></table>
        <div id=shelf>{floats}<i id=last></i><div id=clear></div></div>
        <div id=invalid>Visible</div><button id=zero>Z</button>"#);
    // Keep the 200ms performance target measurable on a release build, independent of the test runner's load.
    let start = Instant::now();
    let p = load(&html);
    eprintln!("M3a hostile document load: {:?}", start.elapsed());
    let edge = node(&p, "edge");
    assert_eq!(edge.style.box_style.grid.grid_column_start, GridLine::Line(10_000));
    assert_eq!(edge.style.box_style.grid.grid_column_end, GridLine::Span(10_000));
    assert!(edge.border_box.x.is_finite() && edge.border_box.height > 0.0);
    assert!(node(&p, "span").border_box.width > 0.0, "large table spans retain the cell");
    let last = node(&p, "last").border_box;
    assert!(last.width > 0.0 && last.height > 0.0, "all 3000 floats survive");
    assert!(node(&p, "clear").border_box.y >= last.bottom(), "float shelf still clears");
    let invalid = node(&p, "invalid");
    assert!(invalid.border_box.height > 0.0, "invalid bgcolor cannot inject a universal rule");
    assert!(!invalid.style.has_transform(), "non-finite matrix rejected");
    let at = p.paint_tree().bounding_client_rect(node(&p, "zero").id.unwrap()).unwrap();
    near(at.width, 0.0, "singular transform");
    let hit = makepad_web_paint::hit_test(p.paint_tree(), Point::new(at.x, at.y));
    assert_ne!(hit.map(|hit| hit.node), node(&p, "zero").id, "collapsed button cannot be hit");
}
