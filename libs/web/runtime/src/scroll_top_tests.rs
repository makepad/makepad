//! Scrolling a watch-style page up and down near its top: fixed masthead, sticky chips,
//! a two-column flex layout, `content-visibility: auto` sections, an intersection observer
//! and scroll listeners that restyle the page and read its geometry.
#![forbid(unsafe_code)]

use crate::page::frame_view::tests::assert_renders_as;
use crate::relayout_local::overlay::tests::assert_same_boxes;
use crate::{PageSession, RuntimeConfig};
use makepad_web_types::{FixedTextMeasurer, PageCommand, Size, WebInputEvent};
use std::time::Duration;

fn watch_page(extra: &str) -> String {
    let mut html = String::from("<!doctype html><html><head><style>
        body{margin:0;font:14px sans-serif}
        #masthead{position:fixed;top:0;left:0;right:0;height:56px;background:#fff;z-index:10}
        #masthead.scrolled{box-shadow:0 1px 4px rgba(0,0,0,.3)}
        #page{margin-top:56px;display:flex;padding:24px}
        #primary{flex:1 1 0;min-width:0;padding-right:24px}
        #player{position:relative;width:100%;height:480px;background:#000}
        #player .controls{position:absolute;left:0;right:0;bottom:0;height:48px}
        #title{font-size:20px;margin:12px 0}
        #owner{display:flex;align-items:center;height:40px}
        #description{background:#eee;padding:12px;border-radius:12px}
        .cv{contain-intrinsic-size:auto 120px}
        .comment{display:flex;margin:8px 0}
        .avatar{width:40px;height:40px;flex:none;border-radius:50%;background:#888}
        .body{flex:1 1 0;min-width:0;padding-left:8px}
        #secondary{width:402px;flex:none}
        #chips{position:sticky;top:56px;background:#fff;height:48px;z-index:2}
        .item{display:flex;margin-bottom:8px}
        .thumb{position:relative;width:168px;height:94px;flex:none;background:#ccc}
        .thumb .time{position:absolute;right:4px;bottom:4px}
        .meta{flex:1 1 0;min-width:0;padding-left:8px}
        </style></head><body>
        <div id=masthead>logo search</div>
        <div id=page><div id=primary>
        <div id=player><div class=controls>controls</div></div>
        <h1 id=title>A video title that is long enough</h1>
        <div id=owner>channel</div>
        <div id=description>");
    for i in 0..8 { html.push_str(&format!("<p>Description line {i} with words to wrap across the column.</p>")); }
    html.push_str("</div><div id=comments>");
    for i in 0..24 {
        html.push_str(&format!("<div class='cv comment' id=c{i}><div class=avatar></div><div class=body>\
            <b>user {i}</b><p>Comment text {i} with enough words to wrap a line or two inside the body column.</p></div></div>"));
    }
    html.push_str("</div></div><div id=secondary><div id=chips>All Related</div>");
    for i in 0..24 {
        html.push_str(&format!("<div class=item id=r{i}><div class=thumb><span class=time>1:0{}</span></div>\
            <div class=meta><b>Related {i}</b><p>channel {i}</p></div></div>", i % 10));
    }
    html.push_str("</div></div>");
    html.push_str(extra);
    html.push_str("</body></html>");
    html
}

fn session(html: &str) -> PageSession {
    let config = RuntimeConfig { deterministic_clock: true, ..RuntimeConfig::default() };
    let mut p = PageSession::new(Size::new(1280., 800.), config);
    p.handle_command(PageCommand::LoadHtml { base_url: "https://t.test/watch".into(), html: html.into() }, &mut FixedTextMeasurer);
    for _ in 0..4 { p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    p
}

const OBSERVED: &str = "<script>const io = new IntersectionObserver(es => { for (const e of es) e.target.toggleAttribute('in-view', e.isIntersecting) });
    document.querySelectorAll('.item').forEach(i => io.observe(i));
    addEventListener('scroll', () => { masthead.classList.toggle('scrolled', scrollY > 0); window.top_now = player.getBoundingClientRect().top; });</script>";

/// Per round of [`scroll_near_top`]: full restyles, boxes of full layouts of the page, and
/// the steps on which an `auto` element started or stopped skipping its contents.
#[derive(Debug, PartialEq)]
struct Round {
    restyles: usize,
    laid_out: usize,
    flips: usize,
}

/// Scrolls the watch page with `extra` from its top to 200 px and back, twice, in 40 px wheel
/// steps. After each step a copy of the page, scrolled alike, restyles and lays out everything
/// again, and both show the same.
fn scroll_near_top(extra: &str) -> [Round; 2] {
    let html = watch_page(extra);
    let (mut p, mut reference) = (session(&html), session(&html));
    [0, 1].map(|round| {
        let (restyles, laid_out) = (p.host.page.full_restyles, p.host.page.work.boxes_laid_out);
        let mut flips = 0;
        for (step, dy) in [40.0; 5].into_iter().chain([-40.0; 5]).enumerate() {
            let shown = p.host.styles.containers.shown_auto.clone();
            for p in [&mut p, &mut reference] {
                p.handle_command(PageCommand::Input(WebInputEvent::Wheel { x: 300., y: 400., dx: 0., dy }), &mut FixedTextMeasurer);
                p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
            }
            flips += usize::from(p.host.styles.containers.shown_auto != shown);
            reference.invalidate_render_tree();
            reference.host.flush_layout(&mut FixedTextMeasurer);
            let what = format!("round {round}, step {step}, scrolled to {}", p.host.paint_tree.viewport_scroll.y);
            assert_eq!(p.host.paint_tree.viewport_scroll, reference.host.paint_tree.viewport_scroll, "{what}");
            assert_renders_as(&p, &reference, false, &what);
            assert_same_boxes(&p, &reference, false, &what);
        }
        Round { restyles: p.host.page.full_restyles - restyles, laid_out: p.host.page.work.boxes_laid_out - laid_out, flips }
    })
}

#[test]
fn content_visibility_flips_near_the_top_restyle_and_lay_out_only_their_contents() {
    let [first, again] = scroll_near_top(&format!("<style>.cv{{content-visibility:auto}}</style>{OBSERVED}"));
    assert!(first.flips > 0 && again.flips > 0, "comments start and stop skipping: {first:?} {again:?}");
    assert_eq!(first.restyles, 0, "full restyles on the first way down and up");
    // A comment shown once keeps the size it had: from then on only its own box is laid out.
    assert_eq!(again, Round { restyles: 0, laid_out: 0, flips: again.flips }, "the second way down and up");
}

#[test]
fn visibility_checks_visit_auto_sizing_candidates_after_a_style_change() {
    use crate::page::frame_view::tests::run;
    let mut p = session("<!doctype html><main id=feed></main><script>
        for (let i=0;i<64;i++) feed.insertAdjacentHTML('beforeend','<section style=height:60px>row</section>');
        </script>");
    assert_eq!(p.host.styles.auto_sized_elements().count(), 0);
    run(&mut p, "const row=feed.lastElementChild; row.id='tracked'; row.style.contentVisibility='auto'");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let id = p.host.page.dom.get_element_by_id(p.host.page.doc, "tracked").unwrap();
    assert_eq!(p.host.styles.auto_sized_elements().map(|(n, _)| n).collect::<Vec<_>>(), [id]);
    assert_eq!(p.host.page.pictures.remembered[&id].skipped, Some(true));
    run(&mut p, "scrollTo(0,3200)");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p.host.page.pictures.remembered[&id].skipped, Some(false));
    run(&mut p, "row.style.contentVisibility='visible';row.style.containIntrinsicHeight='auto 12px'");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    let size = &p.host.page.pictures.remembered[&id];
    assert_eq!((size.skipped, size.block), (None, Some(60.)));
    run(&mut p, "row.remove()");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!p.host.page.pictures.remembered.contains_key(&id));
    assert!(p.host.styles.auto_sizing.is_empty());
}

#[test]
fn automatic_size_tracking_follows_restyled_rows_and_restored_effects() {
    use crate::page::frame_view::tests::run;
    let mut p = session("<!doctype html><main id=feed></main><script>
        for (let i=0;i<64;i++) feed.insertAdjacentHTML('beforeend','<section style=height:60px>row</section>');
        </script>");
    for step in 0..4 {
        run(&mut p, &format!("for(let i=0;i<64;i++) feed.children[i].style.containIntrinsicHeight =
            Math.floor(i/16)==={step} ? 'auto 12px' : 'none'"));
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(p.host.styles.auto_sizing.len(), 16, "group {step}");
    }
    run(&mut p, "const row=feed.lastElementChild;
        const anim=row.animate([{containIntrinsicHeight:'none'},{containIntrinsicHeight:'none'}],1000);
        anim.pause(); anim.currentTime=500");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p.host.styles.auto_sizing.len(), 15);
    run(&mut p, "anim.cancel()");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p.host.styles.auto_sizing.len(), 16);
}

#[test]
fn frame_auto_contents_style_the_children_only_while_shown() {
    let mut p = session("<!doctype html><iframe id=f srcdoc='<!doctype html>
        <style>body{overflow-anchor:none}section{content-visibility:auto}#item{height:37px}</style>
        <div id=space></div><section id=row><div id=wrap><div id=item></div></div></section>'></iframe>");
    let dom = &p.host.page.dom;
    let iframe = dom.get_element_by_id(p.host.page.doc, "f").unwrap();
    let doc = p.host.frames.by_iframe[&iframe].doc;
    let [space, row, wrap, item] = ["space", "row", "wrap", "item"].map(|id| dom.get_element_by_id(doc, id).unwrap());
    let check = |p: &PageSession, shown: bool| {
        let render = &p.host.frames.by_iframe[&iframe].render;
        assert_eq!(p.host.page.pictures.remembered[&row].skipped, Some(!shown));
        assert_eq!(render.styles.elements.contains_key(&item), shown);
        let height = render.paint_tree.find(crate::tree_build::layout_id(item)).map(|n| n.border_box.height);
        assert_eq!(height, shown.then_some(37.));
        // The immediate child keeps a zero-height navigation placeholder.
        assert_eq!(render.styles.elements.contains_key(&wrap), shown);
        let wrapper = render.paint_tree.find(crate::tree_build::layout_id(wrap)).unwrap();
        assert_eq!(wrapper.border_box.height, if shown { 37. } else { 0. });
        assert_eq!(wrapper.children.len(), usize::from(shown));
    };
    check(&p, true);
    for (style, shown) in [("height:3000px", false), ("height:0", true)] {
        p.host.page.dom.set_attr(space, "style", style);
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        check(&p, shown);
    }
}

#[test]
fn visible_auto_contents_survive_a_resize_while_their_ancestor_is_hidden() {
    use crate::page::frame_view::tests::run;
    let mut p = session("<!doctype html><main id=wrapper>
        <section id=row style='content-visibility:auto'><div id=item style='height:37px'></div></section>
        </main>");
    let [row, item] = ["row", "item"].map(|id| p.host.page.dom.get_element_by_id(p.host.page.doc, id).unwrap());
    assert_eq!(p.host.page.pictures.remembered[&row].skipped, Some(false));
    run(&mut p, "wrapper.style.display='none'");
    assert!(!p.host.styles.elements.contains_key(&row));
    p.resize(1200., 800., 1.);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert_eq!(p.host.page.pictures.remembered[&row].skipped, Some(false));
    assert_eq!(run(&mut p, "wrapper.style.display='block'; item.offsetHeight"), "37");
    let height = |p: &PageSession| p.paint_tree().find(crate::tree_build::layout_id(item)).unwrap().border_box.height;
    assert_eq!(height(&p), 37.);

    // Losing the boundary releases its remembered state, but keeps the visible children.
    run(&mut p, "row.style.contentVisibility='visible'");
    p.resize(1100., 800., 1.);
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(!p.host.styles.containers.shown_auto.contains(&row));
    assert_eq!(height(&p), 37.);
}

#[test]
fn skipping_a_shadow_section_drops_styles_of_its_assigned_children() {
    use crate::page::frame_view::tests::run;
    let mut p = session("<!doctype html><div id=holder style='color:red'>
        <span id=item style='container-type:inline-size;display:block'>inside</span></div>
        <div style='height:6000px'></div><script>
        holder.attachShadow({mode:'open'}).innerHTML =
            '<section style=\"height:60px;content-visibility:auto\"><slot></slot></section>';
        </script>");
    let item = p.host.page.dom.get_element_by_id(p.host.page.doc, "item").unwrap();
    assert!(p.host.styles.elements.get(&item).is_some());
    run(&mut p, "scrollTo(0,4000)");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(p.host.styles.elements.get(&item).is_none());
    assert!(p.host.styles.containers.get(&item).is_none());
    run(&mut p, "holder.style.color='blue'");
    assert_eq!(run(&mut p, "getComputedStyle(item).color"), "rgb(0, 0, 255)");
    run(&mut p, "scrollTo(0,0)");
    p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
    assert!(p.host.styles.elements.get(&item).is_some());
    assert_eq!(run(&mut p, "getComputedStyle(item).color"), "rgb(0, 0, 255)");
}

#[test]
fn attributes_on_the_root_and_body_restyle_only_what_they_select() {
    let [first, again] = scroll_near_top("<style>[scrolled] #masthead{color:red} body[docked] #chips{top:0}</style>
        <script>addEventListener('scroll', () => { document.documentElement.toggleAttribute('scrolled', scrollY > 100);
        document.body.toggleAttribute('docked', scrollY > 100); });</script>");
    assert_eq!((first.restyles, again.restyles), (0, 0), "full restyles");
}

#[test]
fn observed_progress_ticks_on_a_page_with_slots_and_skipped_contents() {
    let html = watch_page("<style>
        .cv{content-visibility:auto}
        #movie{display:block;width:100%;height:100%}
        #rail{position:absolute;height:8px;left:0;right:0;bottom:0;overflow:hidden}
        #fill{width:0;height:4px;background:red;transform-origin:left}
        </style>
        <aside id=extra><template shadowrootmode=open>
        <style>slot:has-slotted{color:green}@starting-style{span{opacity:0}}</style>
        <span><slot></slot></span></template>more</aside>
        <script>
        const movie=document.createElement('video');
        const rail=document.createElement('div'), fill=document.createElement('div');
        movie.id='movie';rail.id='rail';fill.id='fill';
        player.appendChild(movie);rail.appendChild(fill);player.appendChild(rail);
        let tick=0, observed=0;
        new ResizeObserver(([e])=>{
            observed=e.contentRect.width;
            fill.setAttribute('aria-valuenow',observed);
        }).observe(fill);
        movie.addEventListener('timeupdate',()=>{
            document.body.toggleAttribute('playing');
            fill.style.width=(++tick*5)+'px';
            fill.style.transform='scaleX('+(tick/20)+')';
            void player.clientWidth;
        });
        function next(){movie.dispatchEvent(new Event('timeupdate'));requestAnimationFrame(next)}
        requestAnimationFrame(next);
        </script>");
    let mut p = session(&html);
    let work = |p: &PageSession| (p.host.page.full_restyles, p.host.page.work.boxes_laid_out);
    let before = work(&p);
    for _ in 0..8 {
        p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer);
        assert_eq!(work(&p), before, "the page stayed laid out around the controls");
    }
    let mut events = Vec::new();
    p.eval_command(1, "tick>=8 && observed===tick*5 && fill.offsetWidth===observed", &mut events);
    assert!(events.iter().any(|e| matches!(e, crate::RuntimeEvent::Page(
        makepad_web_types::PageEvent::EvalResult { ok: true, value, .. }) if value == "true")), "{events:?}");
    let mut reference = session(&html);
    for _ in 0..8 { reference.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); }
    reference.invalidate_render_tree();
    reference.host.flush_layout(&mut FixedTextMeasurer);
    assert_same_boxes(&p, &reference, false, "observed progress controls");
    assert_renders_as(&p, &reference, false, "observed progress controls");
}
