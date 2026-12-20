#![forbid(unsafe_code)]
//! Printing: the list of pages, their boxes and areas, margin boxes, and the live page afterwards.

use makepad_web_net::MockTransport;
use makepad_web_runtime::{PageSession, PrintSettings, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{Color, DisplayItem, DisplayList, EdgeSizes, FixedTextMeasurer, PageCommand, PageEvent, Rect, Size};

const RED: Color = Color::rgb(255, 0, 0);
const LIME: Color = Color::rgb(0, 255, 0);
const BLUE: Color = Color::rgb(0, 0, 255);

fn page(html: &str) -> PageSession {
    let mut page = PageSession::with_transport(Size::new(400., 300.), RuntimeConfig::default(), MockTransport::default());
    let html = format!("<!doctype html><style>body{{margin:0}}</style>{html}");
    page.handle_command(PageCommand::LoadHtml { base_url: "https://example.test/".into(), html }, &mut FixedTextMeasurer);
    page
}

fn eval(page: &mut PageSession, script: &str) -> String {
    page.handle_command(PageCommand::EvalJs { id: 1, source: script.into() }, &mut FixedTextMeasurer).into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "script threw {value}: {script}");
            Some(value)
        }
        _ => None,
    }).expect("script result")
}

/// The lists of the pages of `page`, on paper of 200 by 100 with margins of 10.
fn print(page: &mut PageSession) -> Vec<DisplayList> {
    let settings = PrintSettings { page: Size::new(200., 100.), margins: EdgeSizes::all(10.) };
    page.print(&settings, &mut FixedTextMeasurer).pages.into_iter().map(|p| p.list).collect()
}

/// What a page shows: filled boxes by their colour and texts, where they are on the page.
fn shown(list: &DisplayList) -> (Vec<(Color, Rect)>, Vec<(String, Rect)>) {
    let mut at = vec![[1f32, 0., 0., 1., 0., 0.]];
    let mut clips = vec![Rect::new(0., 0., list.viewport.width, list.viewport.height)];
    let (mut fills, mut texts) = (Vec::new(), Vec::new());
    let place = |m: &[f32; 6], r: Rect| {
        let corner = |x: f32, y: f32| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]);
        let ((x0, y0), (x1, y1)) = (corner(r.x, r.y), corner(r.x + r.width, r.y + r.height));
        Rect::new(x0.min(x1), y0.min(y1), (x1 - x0).abs(), (y1 - y0).abs())
    };
    let cut = |a: Rect, b: Rect| {
        let (x, y) = (a.x.max(b.x), a.y.max(b.y));
        Rect::new(x, y, (a.x + a.width).min(b.x + b.width) - x, (a.y + a.height).min(b.y + b.height) - y)
    };
    for item in &list.items {
        let m = *at.last().unwrap();
        match item {
            DisplayItem::PushTransform([a, b, c, d, e, f]) => at.push([m[0] * a + m[2] * b, m[1] * a + m[3] * b,
                m[0] * c + m[2] * d, m[1] * c + m[3] * d, m[0] * e + m[2] * f + m[4], m[1] * e + m[3] * f + m[5]]),
            DisplayItem::PushScroll { offset, .. } => at.push([m[0], m[1], m[2], m[3],
                m[4] - m[0] * offset.x - m[2] * offset.y, m[5] - m[1] * offset.x - m[3] * offset.y]),
            DisplayItem::PopTransform | DisplayItem::PopScroll => { at.pop(); }
            DisplayItem::PushClip { rect, .. } => clips.push(cut(*clips.last().unwrap(), place(&m, *rect))),
            DisplayItem::PopClip => { clips.pop(); }
            DisplayItem::FillRect { rect, color, .. } if color.a > 0 => {
                let rect = cut(*clips.last().unwrap(), place(&m, *rect));
                if rect.width > 0. && rect.height > 0. { fills.push((*color, rect)); }
            }
            DisplayItem::TextRun { pos, span, .. } => {
                let at = cut(*clips.last().unwrap(), place(&m, Rect::new(pos.x, pos.y, 1., 1.)));
                let text = &list.text_arena[span.start as usize..(span.start + span.len) as usize];
                if at.width > 0. && at.height > 0. { texts.push((text.trim().to_owned(), at)); }
            }
            _ => {}
        }
    }
    (fills, texts)
}

fn fills(list: &DisplayList, color: Color) -> Vec<Rect> {
    shown(list).0.into_iter().filter(|f| f.0 == color).map(|f| f.1).collect()
}

fn text(list: &DisplayList) -> String {
    shown(list).1.into_iter().map(|t| t.0).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(" ")
}

#[test]
fn content_flows_through_page_areas() {
    let mut tab = page("<div style='height:100px;background:#f00'></div><div style='height:60px;background:#0f0'></div>\
        <div style='position:fixed;right:0;bottom:0;width:10px;height:10px;background:#00f'></div>");
    let pages = print(&mut tab);
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].viewport, Size::new(200., 100.));
    assert_eq!(fills(&pages[0], RED), [Rect::new(10., 10., 180., 80.)]);
    assert_eq!(fills(&pages[1], RED), [Rect::new(10., 10., 180., 20.)]);
    assert_eq!(fills(&pages[1], LIME), [Rect::new(10., 30., 180., 60.)]);
    for page in &pages { assert_eq!(fills(page, BLUE), [Rect::new(180., 80., 10., 10.)], "a fixed box is on every page"); }
}

#[test]
fn breaks_names_and_sides_make_the_page_list() {
    let mut tab = page("<style>@page{margin:10px} @page wide{size:300px 100px} @page:left{background:#00f} @page:blank{background:#0f0}\
        @page wide:first{size:50px}</style>\
        <p>a<p style='break-before:page'>b<p style='page:wide'>c<div style='page:wide'><div style='break-before:right'>d</div></div>");
    let pages = print(&mut tab);
    let found: Vec<_> = pages.iter().map(|p| (p.viewport.width, text(p))).collect();
    let expected = [(200., "a"), (200., "b"), (300., "c"), (300., ""), (300., "d")].map(|(w, t)| (w, t.to_owned()));
    assert_eq!(found, expected);
    let colours: Vec<_> = pages.iter().map(|p| shown(p).0.first().map(|f| f.0)).collect();
    assert_eq!(colours, [None, Some(BLUE), None, Some(LIME), None]);
}

#[test]
fn print_media_and_the_page_cascade_apply() {
    let mut tab = page("<style media=print>i{display:none}</style>\
        <style>@media screen{p{display:none}} @media print and (max-width:180px){b{display:none}}\
        @layer top{@page{margin:30px!important}} @page{margin:20px!important;size:100px} @page:first{margin:0}\
        @supports (color:red){@page{size:150px 120px}} @media screen{@page{size:1in}}\
        div{width:100vw;height:100vh;background:#f00}</style><i>i</i><b>b</b><p style='position:absolute'>p</p><div></div>");
    let pages = print(&mut tab);
    assert_eq!((pages.len(), pages[0].viewport), (1, Size::new(150., 120.)));
    assert_eq!(fills(&pages[0], RED), [Rect::new(30., 30., 90., 60.)]);
    assert_eq!(text(&pages[0]), "p");
}

#[test]
fn margins_and_lengths_size_the_page_box() {
    let size = |css: &str| {
        let list = print(&mut page(&format!("<style>@page{{{css}}} html{{background:#f00}}</style>x"))).remove(0);
        (list.viewport, fills(&list, RED)[0])
    };
    let mm = 96. / 25.4;
    assert_eq!(size("size:a4 landscape;margin:0").0, Size::new(297. * mm, 210. * mm));
    assert_eq!(size("size:portrait;margin:0").0, Size::new(100., 200.));
    assert_eq!(size("size:100px;width:60px;height:40px;margin:auto 0 0 auto"), (Size::new(100., 100.), Rect::new(40., 60., 60., 40.)));
    assert_eq!(size("width:60px;height:40px;margin:5px"), (Size::new(70., 50.), Rect::new(5., 5., 60., 40.)));
    assert_eq!(size("size:100px;margin:10%;padding:5px"), (Size::new(100., 100.), Rect::new(10., 10., 80., 80.)), "the canvas is under the padding");
    assert_eq!(size("size:100px 50px;margin:0 0 10px;page-orientation:rotate-left"), (Size::new(50., 100.), Rect::new(0., 0., 40., 100.)));
}

#[test]
fn margin_boxes_take_their_share_of_an_edge() {
    let mut tab = page("<style>html{counter-reset:n 4} @page{margin:20px;size:200px 100px;counter-increment:n;\
        @top-left{content:'';background:#f00} @top-right{content:'';width:40px;background:#0f0}\
        @bottom-center{content:'p' counter(page) ' of ' counter(pages) ' n' counter(n)} @left-middle{width:50px}\
        @right-bottom{content:'';background:#00f;height:25%}}</style><p>one<p style='break-before:page'>two");
    let pages = print(&mut tab);
    assert_eq!(fills(&pages[0], RED), [Rect::new(20., 0., 120., 20.)]);
    assert_eq!(fills(&pages[0], LIME), [Rect::new(140., 0., 40., 20.)]);
    assert_eq!(fills(&pages[0], BLUE), [Rect::new(180., 65., 20., 15.)]);
    assert_eq!(text(&pages[0]), "one p1 of 2 n5");
    assert_eq!(text(&pages[1]), "two p2 of 2 n6");
}

#[test]
fn pages_of_another_size_go_on_where_the_last_one_ended() {
    let mut tab = page("<style>@page{margin:0;size:100px} @page:first{size:100px 70px}</style>\
        <div style='height:90px;background:#f00'></div><div style='height:30px;background:#0f0'></div>");
    let pages = print(&mut tab);
    assert_eq!(pages.iter().map(|p| p.viewport.height).collect::<Vec<_>>(), [70., 100.]);
    assert_eq!(fills(&pages[0], RED), [Rect::new(0., 0., 100., 70.)]);
    assert_eq!((fills(&pages[1], RED), fills(&pages[1], LIME)), (vec![Rect::new(0., 0., 100., 20.)], vec![Rect::new(0., 20., 100., 30.)]));
}

#[test]
fn what_may_not_be_broken_goes_on_over_the_next_pages() {
    let whole = "width:20px;height:200px;contain:size;background:#f00";
    let after = "<div style='width:20px;height:10px;background:#0f0'></div>";
    // Pages 1 to 3 have 80, 80 and 40 px of it, and what follows starts there too.
    for before in ["", "<div style='break-after:page;height:5px'></div>"] {
        let pages = print(&mut page(&format!("{before}<div style='{whole}'></div>{after}")));
        let first = pages.len() - 3;
        let shown: Vec<_> = pages[first..].iter().map(|p| fills(p, RED)[0].height).collect();
        assert_eq!((first, shown), (usize::from(!before.is_empty()), vec![80., 80., 40.]));
        assert_eq!(fills(&pages[first + 2], LIME), [Rect::new(10., 50., 20., 10.)]);
    }
    // In a box it overflows it holds back only what is in there.
    let pages = print(&mut page(&format!("<div style='height:40px;border:2px solid'><div style='{whole}'></div>a</div>{after}")));
    assert_eq!((pages.len(), fills(&pages[0], LIME), text(&pages[2])), (3, vec![Rect::new(10., 54., 20., 10.)], "a".to_owned()));
    // One that is out of the flow holds nothing back.
    let pages = print(&mut page(&format!("<div style='position:absolute;top:30px;{whole}'></div>{after}")));
    assert_eq!(pages.iter().map(|p| fills(p, RED)[0].height).collect::<Vec<_>>(), [50., 80., 70.]);
    assert_eq!(fills(&pages[0], LIME), [Rect::new(10., 10., 20., 10.)]);
}

#[test]
fn positioned_boxes_have_their_place_on_the_pages() {
    let mut tab = page("<div style='height:30px'></div><div style='break-before:page;height:150px'></div>\
        <div style='position:fixed;bottom:0'>f</div>\
        <div style='position:absolute;top:60px;left:5px;width:20px;height:40px;background:#f00'>\
        <div style='position:absolute;top:400px'>a</div></div>");
    let pages = print(&mut tab);
    assert_eq!(pages.len(), 6, "to the last box, also over pages without any");
    assert_eq!(text(&pages[4]) + &text(&pages[5]), "ff a");
    assert_eq!(fills(&pages[0], RED), [Rect::new(15., 70., 20., 20.)], "the break in the content does not end it");
    assert_eq!(fills(&pages[1], RED), [Rect::new(15., 10., 20., 20.)]);
    let fixed = shown(&pages[0]).1.remove(0);
    assert_eq!((fixed.0.as_str(), fixed.1.x), ("f", 10.));
    for page in &pages { assert_eq!(shown(page).1[0], fixed); }
}

#[test]
fn pages_end_with_their_content() {
    let count = |html: &str| print(&mut page(html)).len();
    // A margin ends with the page.
    assert_eq!(count("<style>body{margin:8px}</style><p style='position:absolute'>a</p><div style='height:70px'></div>"), 1);
    assert_eq!(count("<p style='position:absolute'>a</p><div style='height:90px'></div>"), 2);
    // The only box in another breaks with it or not at all.
    let table = "<div style='height:50px'></div><table style='border-spacing:2px'><tbody style='break-inside:avoid'><tr><td style='height:90px;padding:0'>";
    assert_eq!(count(table), 3);
}

#[test]
fn printing_leaves_the_page_as_it_was() {
    let mut tab = page("<style>div{width:50px;height:50px;background:#f00;transition:background-color 1s}\
        @media print{div{background:#0f0}}</style><div></div>\
        <script>log=[];for(const t of ['beforeprint','afterprint','transitionrun'])addEventListener(t,e=>log.push(e.type))</script>");
    let before = tab.display_list().cloned();
    let pages = print(&mut tab);
    assert_eq!(fills(&pages[0], LIME).len(), 1, "a change to print media starts no transition");
    tab.poll(&mut FixedTextMeasurer);
    assert_eq!(tab.display_list().cloned(), before);
    assert_eq!(eval(&mut tab, "log+getComputedStyle(document.querySelector('div')).backgroundColor"), "beforeprint,afterprintrgb(255, 0, 0)");
}
