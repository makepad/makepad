//! Replay deterministic inputs in independent documents and compare the frames they present.
#![forbid(unsafe_code)]

use makepad_web_net::MockTransport;
use makepad_web_paint::{build_display_list, rasterize_display_list, root_scroll_bounds};
use makepad_web_runtime::{PageSession, RuntimeConfig, RuntimeEvent};
use makepad_web_types::{FixedTextMeasurer, PageCommand, PageEvent, Point, Size, WebInputEvent};
use std::time::Duration;

const VIEW: Size = Size::new(120., 96.);
const CONTENT: &str = "<!doctype html><style>body{margin:0} #leaf{width:24px;height:20px;background:#d21}
    #leaf.on{width:50%;background:#27e} #tail{height:200px;background:#eee}</style>
    <div id=leaf></div><div id=text>a</div><div id=tail></div>
    <script>
    var order=[];
    document.getElementById('leaf').addEventListener('click',function(){
        var x=this, log=order;
        Promise.resolve().then(()=>log.push('promise'));
        requestAnimationFrame(start=>{
            log.push('first');
            x.style.marginLeft='4px';
            requestAnimationFrame(now=>{
                log.push('second');
                x.style.marginLeft=Math.round(now-start)+'px';
            });
        });
    });
    </script>";

fn tab(html: &str) -> PageSession {
    let mut p = PageSession::with_transport(VIEW, RuntimeConfig::default(), MockTransport::default());
    p.handle_command(PageCommand::LoadHtml { base_url: "https://oracle.test/".into(), html: html.into() }, &mut FixedTextMeasurer);
    p.poll_until_idle(&mut FixedTextMeasurer, Duration::from_millis(500));
    assert!(!p.is_loading());
    p.advance_time(Duration::ZERO, false, &mut FixedTextMeasurer);
    p
}

fn eval(p: &mut PageSession, source: &str) -> String {
    let events = p.handle_command(PageCommand::EvalJs { id: 1, source: source.into() }, &mut FixedTextMeasurer);
    events.into_iter().find_map(|e| match e {
        RuntimeEvent::Page(PageEvent::EvalResult { ok, value, .. }) => {
            assert!(ok, "eval failed: {value} in {source}");
            Some(value)
        }
        _ => None,
    }).expect("script result")
}

struct Replay {
    incremental: PageSession,
    full: PageSession,
    window: String,
}

impl Replay {
    fn new(depth: usize) -> Self {
        let mut html = CONTENT.to_owned();
        for _ in 0..depth {
            let srcdoc = html.replace('&', "&amp;").replace('"', "&quot;");
            html = format!("<!doctype html><style>html,body{{margin:0;height:100%}}
                iframe{{display:block;width:100%;height:100%;border:0}}</style><iframe srcdoc=\"{srcdoc}\"></iframe>");
        }
        Self { incremental: tab(&html), full: tab(&html), window: format!("window{}", ".frames[0]".repeat(depth)) }
    }

    fn step(&mut self, label: &str, action: impl Fn(&mut PageSession)) {
        self.full.invalidate_render_tree();
        action(&mut self.incremental);
        action(&mut self.full);
        // An observation may follow an operation with its own fast path (including scrolling).
        self.full.invalidate_render_tree();
        self.full.poll(&mut FixedTextMeasurer);
        let source = format!("(function(w){{
            var d=w.document, ids=['leaf','text','inserted','tail'];
            return JSON.stringify([ids.map(id=>{{
                var e=d.getElementById(id);
                if(!e)return null;
                var r=e.getBoundingClientRect();
                return [id,r.x,r.y,r.width,r.height,e.textContent];
            }}),w.order]);
        }})({})", self.window);
        let state = eval(&mut self.incremental, &source);
        assert_eq!(state, eval(&mut self.full, &source), "{label}: element rects, text and callback order");
        for (x, y) in [(2., 2.), (30., 8.), (60., 20.), (5., 35.), (10., 70.)] {
            let hit = |p: &mut PageSession| p.devtools_hit_test(Point::new(x, y)).map(|h| (h.tag, h.id_attr));
            assert_eq!(hit(&mut self.incremental), hit(&mut self.full), "{label}: target at {x},{y}");
        }
        let (mut current, mut reference) = (self.incremental.paint_tree(), self.full.paint_tree());
        loop {
            assert_eq!(root_scroll_bounds(current), root_scroll_bounds(reference), "{label}: viewport scroll range");
            assert_eq!(current.viewport_scroll, reference.viewport_scroll, "{label}: viewport scroll offset");
            assert_eq!(current.subframes.len(), reference.subframes.len(), "{label}: attached frames");
            let Some(child) = current.subframes.values().next() else { break };
            current = child;
            reference = reference.subframes.values().next().unwrap();
        }
        let actual = rasterize_display_list(self.incremental.display_list().unwrap(), &Default::default());
        let tree = self.full.paint_tree();
        let all = build_display_list(tree, tree.viewport);
        let expected = rasterize_display_list(&all, &Default::default());
        assert_eq!((actual.width, actual.height), (expected.width, expected.height), "{label}: framebuffer size");
        if let Some(i) = actual.rgba.iter().zip(&expected.rgba).position(|(a, b)| a != b) {
            panic!("{label}: first different pixel at {},{}", (i / 4) % actual.width as usize, (i / 4) / actual.width as usize);
        }
    }

    fn script(&mut self, label: &str, body: &str) {
        let source = format!("(function(w){{var d=w.document,leaf=d.getElementById('leaf'); {body} }})({})", self.window);
        self.step(label, |p| { eval(p, &source); });
    }
}

fn replay(depth: usize) {
    let mut tabs = Replay::new(depth);
    tabs.step("initial", |_| {});
    assert_eq!(tabs.incremental.devtools_hit_test(Point::new(2., 2.)).unwrap().id_attr, "leaf");
    tabs.script("class", "leaf.className='on'");
    tabs.script("inline style", "leaf.style.height='25px'");
    tabs.script("text", "d.getElementById('text').firstChild.data='changed'");
    tabs.script("insert", "var e=d.createElement('div'); e.id='inserted'; e.textContent='new'; d.body.insertBefore(e,d.getElementById('tail'))");
    tabs.step("resize", |p| {
        p.handle_command(PageCommand::Input(WebInputEvent::Resize { width: 108., height: 80., dpi: 1. }), &mut FixedTextMeasurer);
    });
    tabs.step("schedule animation", |p| {
        for event in [WebInputEvent::MouseDown { x: 2., y: 2., button: 0, clicks: 1 },
            WebInputEvent::MouseUp { x: 2., y: 2., button: 0 }] {
            p.handle_command(PageCommand::Input(event), &mut FixedTextMeasurer);
        }
    });
    for label in ["first animation frame", "second animation frame"] {
        tabs.step(label, |p| { p.advance_time(Duration::from_millis(16), true, &mut FixedTextMeasurer); });
    }
    assert_eq!(eval(&mut tabs.incremental, &format!("{}.order.join(',')", tabs.window)), "promise,first,second");
    tabs.step("wheel", |p| {
        p.handle_command(PageCommand::Input(WebInputEvent::Wheel { x: 8., y: 44., dx: 0., dy: 32. }), &mut FixedTextMeasurer);
    });
    let mut tree = tabs.incremental.paint_tree();
    for _ in 0..depth { tree = tree.subframes.values().next().expect("active child frame"); }
    assert!(tree.viewport_scroll.y > 0., "wheel reached the document at depth {depth}");
    tabs.script("remove", "d.getElementById('inserted').remove()");
}

#[test]
fn root_incremental_matches_full() { replay(0); }

#[test]
fn child_incremental_matches_full() { replay(1); }

#[test]
fn grandchild_incremental_matches_full() { replay(2); }

#[test]
fn one_leaf_work_stays_bounded_as_sibling_subtrees_grow() {
    for n in [16, 64, 256] {
        let html = format!("<!doctype html><style>*{{box-sizing:border-box}} body{{margin:0}}
            #leaf{{width:72px;height:20px}} .bold{{font-weight:bold;background:#39f}}</style>
            <div id=leaf>leaf</div>{}", "<section><div><span>peer</span></div></section>".repeat(n));
        let mut p = tab(&html);
        p.devtools_start_perf_recording();
        let before = p.render_work();
        eval(&mut p, "document.getElementById('leaf').className='bold'");
        let after = p.render_work();
        let trace = p.devtools_stop_perf_recording();
        // This author rule matches every element whose style was computed, even when
        // all of its properties kept their previous values.
        let styled: u64 = trace.hot_selectors.iter().filter(|h| h.selector == "*").map(|h| h.matches).sum();
        let boxes = after.boxes_laid_out - before.boxes_laid_out;
        let lists = after.display_lists_rebuilt - before.display_lists_rebuilt;
        assert!((1..=8).contains(&styled) && boxes <= 12 && lists <= 2,
            "{n} siblings: {styled} universal matches, {boxes} layout boxes, {lists} display-list rebuilds");
        let actual = rasterize_display_list(p.display_list().unwrap(), &Default::default());
        assert_eq!(actual.pixel(60, 10), makepad_web_types::Color::rgb(51, 153, 255));
        p.invalidate_render_tree();
        p.poll(&mut FixedTextMeasurer);
        let reference = rasterize_display_list(&build_display_list(p.paint_tree(), VIEW), &Default::default());
        assert!(actual.rgba == reference.rgba, "{n} siblings: changed leaf differs from full rendering");
    }
}
