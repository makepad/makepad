//! Baseline work counts and timings on a deterministic 19,000-node document shaped like a video
//! watch page, for the browser rearchitecture (wave G0).
//!
//! The page has a fixed masthead, a sticky sidebar of 200 shadow-DOM recommendation cards
//! (`::slotted`, `:has-slotted`, a container query), a video with two 1312x984 ambient canvases,
//! a description and a comment list in a size container, rounded cards, `@starting-style` on new
//! items, an anchored tooltip, a fixed menu, and 200 elements watched by both a ResizeObserver and
//! an IntersectionObserver. Each workload reports what it restyled and laid out, read from the
//! runtime's own counters, so the counts are exact on every build, and how much of that the perf
//! recording attributed to frames: an update whose picture did not change sends no frame, so its
//! work goes unrecorded there. Wall times are informative: `ms_recorded` includes the perf
//! recording's own cost, and only a build without debug assertions (`--release`, native) repeats
//! each workload unrecorded for `ms_min` and `ms_median`.
//!
//! The workloads run in turn on one document, each from where the last left it (`dom_nodes` says
//! where that was), and the run ends by checking the incremental document against a full rebuild
//! of its own DOM.
#![forbid(unsafe_code)]

mod rearch_oracle_common;

use makepad_web_runtime::PerfFrameSample;
use makepad_web_types::{Point, Size, WebInputEvent};
use rearch_oracle_common::{same_lines, Doc};
use std::fmt::Write;
use std::time::Instant;

const VIEW: Size = Size::new(1280., 800.);
const NODES: usize = 19_000;
const RECS: usize = 200;
const COMMENTS: usize = 788;
/// Hashtags in the description that bring the node count to exactly `NODES`.
const TAGS: usize = 10;
const OBSERVED: usize = 200;
/// Unrecorded timed repetitions of each workload: none under debug assertions (the JIT's test
/// profile), several in a native release build.
const REPS: usize = if cfg!(debug_assertions) { 0 } else { 7 };

const CSS: &str = "*{box-sizing:border-box}\
body{margin:0;font:14px/20px Roboto,Arial,sans-serif;background:rgb(255,255,255);color:rgb(15,15,15)}\
#masthead{position:fixed;top:0;left:0;right:0;height:56px;display:flex;align-items:center;gap:16px;padding:0 16px;background:rgb(255,255,255);z-index:2000}\
.logo{width:90px;height:20px;background:rgb(255,0,0);border-radius:4px}\
#search{flex:1;max-width:640px;display:flex;height:40px;border:1px solid rgb(204,204,204);border-radius:20px;overflow:hidden}\
#search input{flex:1;border:0;padding:0 16px}#search button{width:64px;border:0;background:rgb(248,248,248)}\
.mbtn{width:40px;height:40px;border-radius:50%;background:rgb(242,242,242);flex:none}\
#page{padding-top:56px}#columns{display:flex;gap:24px;max-width:1280px;margin:0 auto;padding:24px}\
#primary{flex:1;min-width:0}\
#player{position:relative;aspect-ratio:16/9;background:rgb(0,0,0);border-radius:12px;isolation:isolate}\
#player video{position:absolute;inset:0;width:100%;height:100%;border-radius:12px}\
.ambient{position:absolute;inset:0;width:100%;height:100%;filter:blur(60px);opacity:.5;transform:scale(1.1);z-index:-1}\
#title{font-size:20px;line-height:28px;font-weight:600;margin:12px 0}\
#owner{display:flex;align-items:center;gap:12px}.avatar{width:40px;height:40px;border-radius:50%;background:rgb(204,204,204);flex:none}\
.share{anchor-name:--share;border:0;border-radius:18px;padding:0 16px;height:36px;background:rgb(242,242,242)}\
#desc{background:rgb(242,242,242);border-radius:12px;padding:12px;margin:12px 0}.tag{color:rgb(6,95,212);margin-right:4px}\
#comments{container:comments / inline-size}\
.ct{display:flex;gap:16px;margin:16px 0}.ct .av{width:40px;height:40px;border-radius:50%;background:rgb(221,221,221);flex:none}\
.cb{flex:1;min-width:0}.hd{font-size:13px;line-height:18px}.au{font-weight:500;color:rgb(15,15,15);margin-right:4px}.tm{color:rgb(96,96,96)}\
.tx{margin:2px 0}.tb{display:flex;gap:8px;align-items:center}.tb button{border:0;background:transparent;border-radius:16px;padding:4px 8px}\
.tb .lk.liked{color:rgb(6,95,212)}.more{color:rgb(6,95,212);border:0;background:transparent;border-radius:16px;padding:4px 8px}\
@container comments (max-width: 600px){.ct .av{width:24px;height:24px}}\
.ct.fresh{transition:opacity .2s}@starting-style{.ct.fresh{opacity:0}}\
#secondary{width:402px;flex:none;position:sticky;top:56px;align-self:flex-start}\
#chips{display:flex;flex-wrap:wrap;gap:12px;margin-bottom:12px}.chip{padding:6px 12px;border-radius:8px;background:rgb(242,242,242)}\
yt-lockup{display:block;margin-bottom:8px;container:lockup / inline-size}\
html.dark body{background:rgb(15,15,15);color:rgb(241,241,241)}html.dark .au{color:rgb(241,241,241)}\
html.dark .chip,html.dark #desc{background:rgb(39,39,39)}\
#tooltip{position:absolute;position-anchor:--share;top:anchor(bottom);left:anchor(left);margin-top:8px;padding:8px;border-radius:4px;\
background:rgb(97,97,97);color:rgb(255,255,255);display:none;z-index:2100}#tooltip.open{display:block}\
#menu{position:fixed;right:24px;top:64px;width:240px;padding:8px 0;border-radius:12px;background:rgb(255,255,255);\
box-shadow:0 4px 32px rgba(0,0,0,.1);display:none;z-index:2200}#menu.open{display:block}\
#menu .item{height:36px;padding:0 16px;display:flex;align-items:center}";

const LOCKUP_CSS: &str = ":host{display:flex;gap:8px}\
.thumb{position:relative;width:168px;height:94px;border-radius:8px;background:rgb(204,204,204);flex:none;overflow:hidden}\
.dur{position:absolute;right:4px;bottom:4px;padding:1px 4px;border-radius:4px;background:rgba(0,0,0,.8);color:rgb(255,255,255);font-size:12px}\
.meta{flex:1;min-width:0}\
::slotted([slot=title]){display:block;font-weight:500;font-size:14px;line-height:20px;max-height:40px;overflow:hidden}\
::slotted([slot=meta]){display:block;color:rgb(96,96,96);font-size:12px}\
slot[name=badge]:has-slotted{display:inline-block;margin-top:4px;padding:1px 4px;border-radius:2px;background:rgb(242,242,242)}\
@container lockup (max-width: 300px){.thumb{width:120px;height:68px}}";

const COMMENT_TEXT: [&str; 4] = ["great video, thanks", "the part at 3:12 explains it well and I watched it twice to be sure",
    "first", "this deserves far more views than it has right now"];

/// One comment thread: 20 DOM nodes.
fn comment(i: usize) -> String {
    format!("<div class=\"ct\" id=c{i}><div class=av></div><div class=cb><div class=hd><a class=au>@viewer{i}</a>\
        <span class=tm>{} days ago</span></div><p class=tx>Comment {i}: {}</p><div class=tb><button class=lk>{}</button>\
        <button class=dl>-</button><button class=rp>Reply</button></div><div class=rs><button class=more>{} replies</button></div></div></div>",
        1 + i % 30, COMMENT_TEXT[i % 4], 10 + i * 7 % 900, i % 12)
}

/// The page's own builder of the same thread for later continuations, fading in.
const COMMENT_JS: &str = "window.comment=function(i){var t=COMMENT_TEXT;\
return '<div class=\"ct fresh\" id=c'+i+'><div class=av></div><div class=cb><div class=hd><a class=au>@viewer'+i+'</a>'+\
'<span class=tm>'+(1+i%30)+' days ago</span></div><p class=tx>Comment '+i+': '+t[i%4]+'</p><div class=tb><button class=lk>'+(10+i*7%900)+'</button>'+\
'<button class=dl>-</button><button class=rp>Reply</button></div><div class=rs><button class=more>'+(i%12)+' replies</button></div></div></div>'};";

fn page() -> String {
    let mut h = format!("<!doctype html><html><head><style>{CSS}</style></head><body>\
        <div id=masthead><div class=logo></div><div id=search><input placeholder=Search><button>Go</button></div>\
        <div class=mbtn></div><div class=mbtn></div><div class=mbtn></div></div>\
        <div id=menu><div class=item>Save</div><div class=item>Clip</div><div class=item>Report</div>\
        <div class=item>Transcript</div><div class=item>Download</div><div class=item>Thanks</div></div>\
        <div id=page><div id=columns><div id=primary>\
        <div id=player><canvas class=ambient id=ambient0 width=1312 height=984></canvas>\
        <canvas class=ambient id=ambient1 width=1312 height=984></canvas><video id=video width=1280 height=720 muted></video></div>\
        <h1 id=title>A deterministic video page for layout baselines</h1>\
        <div id=owner><div class=avatar></div><div><a>Channel name</a><span> 1.2M subscribers</span></div>\
        <button class=share id=share>Share</button><div id=tooltip>Share this video</div></div><div id=desc>");
    for p in 0..5 { let _ = write!(h, "<p>Description paragraph {p} with links, credits and chapters.</p>"); }
    for t in 0..TAGS { let _ = write!(h, "<span class=tag>#tag{t}</span>"); }
    h.push_str("</div><div id=comments><div id=list>");
    for i in 0..COMMENTS { h.push_str(&comment(i)); }
    h.push_str("</div></div></div><div id=secondary><div id=chips>");
    for c in 0..10 { let _ = write!(h, "<span class=chip>Chip {c}</span>"); }
    h.push_str("</div>");
    for r in 0..RECS {
        let _ = write!(h, "<yt-lockup id=r{r}><template shadowrootmode=open><style>{LOCKUP_CSS}</style><div class=thumb>\
            <span class=dur>{}:{:02}</span></div><div class=meta><slot name=title></slot><slot name=meta></slot><slot name=badge></slot>\
            </div></template><span slot=title>Recommended video {r} with a title long enough to wrap</span>\
            <span slot=meta>Channel {} - {}K views</span>{}</yt-lockup>",
            3 + r % 40, r * 7 % 60, r % 37, 10 + r * 13 % 990, if r % 3 == 0 { "<span slot=badge>New</span>" } else { "" });
    }
    let texts = COMMENT_TEXT.map(|t| format!("'{t}'")).join(",");
    let _ = write!(h, "</div></div></div><script>var roHits=0,ioHits=0;{}\
        var ro=new ResizeObserver(function(es){{roHits+=es.length}});\
        var io=new IntersectionObserver(function(es){{ioHits+=es.length}},{{threshold:[0,0.5,1]}});\
        var watched=Array.prototype.slice.call(document.querySelectorAll('yt-lockup'),0,{half})\
        .concat(Array.prototype.slice.call(document.querySelectorAll('.ct'),0,{half}));\
        watched.forEach(function(e){{ro.observe(e);io.observe(e)}});\
        ['ambient0','ambient1'].forEach(function(id){{var c=document.getElementById(id).getContext('2d');\
        c.fillStyle='rgb(40,60,90)';c.fillRect(0,0,1312,984)}});</script></body></html>",
        COMMENT_JS.replace("COMMENT_TEXT", &format!("[{texts}]")), half = OBSERVED / 2);
    h
}

/// What one workload did, from the runtime's counters.
#[derive(Clone, Copy)]
struct Work {
    /// The DOM's node count before the workload (detached nodes count until they are reaped).
    nodes: usize,
    /// Elements matched against the document's universal rule: light-DOM elements styled.
    styled: u64,
    /// Output fragments produced by full and local layouts, including copies.
    boxes: usize,
    laid_out: usize,
    in_flow: usize,
    copied: usize,
    reused: usize,
    retained: usize,
    display_lists: usize,
    /// Frames sent, and what the perf recording attributed to them: style recalculations (a full
    /// restyle adds every element), full layout passes (local relayouts are not passes), forced
    /// layouts, and style, layout and paint time in microseconds.
    frames: usize,
    style_dirty: u64,
    passes: u64,
    forced_layouts: u64,
    style_us: u64,
    layout_us: u64,
    build_us: u64,
    reconcile_us: u64,
    js_us: u64,
    paint_us: u64,
    /// Wall time of the recorded run.
    ms: f64,
}

impl Work {
    fn of(doc: &mut Doc, act: &dyn Fn(&mut Doc)) -> Self {
        let nodes = doc.page.dom().node_count();
        doc.page.devtools_start_perf_recording();
        let before = doc.page.render_work();
        let initial = doc.page.layout_work();
        let t = Instant::now();
        act(doc);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let after = doc.page.render_work();
        let layout = doc.page.layout_work();
        let trace = doc.page.devtools_stop_perf_recording();
        let sum = |f: fn(&PerfFrameSample) -> u64| trace.frames.iter().map(f).sum::<u64>();
        Self {
            nodes,
            styled: trace.hot_selectors.iter().filter(|h| h.selector == "*").map(|h| h.matches).sum(),
            style_dirty: sum(|f| f.style_dirty_count as u64),
            passes: sum(|f| f.layout_passes as u64),
            boxes: after.boxes_laid_out - before.boxes_laid_out,
            laid_out: layout.laid_out - initial.laid_out,
            in_flow: layout.in_flow_laid_out - initial.in_flow_laid_out,
            copied: layout.copied - initial.copied,
            reused: layout.reused_subtrees - initial.reused_subtrees,
            retained: layout.retained_subtrees - initial.retained_subtrees,
            display_lists: after.display_lists_rebuilt - before.display_lists_rebuilt,
            frames: trace.frames.len(),
            forced_layouts: sum(|f| f.forced_sync_layouts as u64),
            style_us: sum(|f| (f.phases.style_engine_us + f.phases.style_recalc_us) as u64),
            layout_us: sum(|f| f.phases.layout_total_us as u64),
            build_us: sum(|f| f.phases.layout_build_us as u64),
            reconcile_us: sum(|f| f.phases.dom_reconcile_us as u64),
            js_us: sum(|f| f.phases.js_exec_us as u64),
            paint_us: sum(|f| (f.phases.paint_build_us + f.phases.raster_plan_us) as u64),
            ms,
        }
    }
}

struct Report {
    out: String,
    full: Work,
}

impl Report {
    /// Records `act` once, then times `REPS` unrecorded repetitions, each after `undo`. The
    /// document stays acted on, the same in every build, and later workloads start from there.
    /// Returns the recorded work.
    fn workload(&mut self, doc: &mut Doc, name: &str, act: &dyn Fn(&mut Doc), undo: &dyn Fn(&mut Doc)) -> Work {
        let work = Work::of(doc, act);
        let mut max_layout = 0;
        let mut max_in_flow = 0;
        let mut max_copied = 0;
        let mut min_retained = usize::MAX;
        let mut ms: Vec<f64> = (0..REPS).map(|_| {
            undo(doc);
            let before = doc.page.layout_work();
            let t = Instant::now();
            act(doc);
            let elapsed = t.elapsed().as_secs_f64() * 1e3;
            let after = doc.page.layout_work();
            max_layout = max_layout.max(after.laid_out - before.laid_out);
            max_in_flow = max_in_flow.max(after.in_flow_laid_out - before.in_flow_laid_out);
            max_copied = max_copied.max(after.copied - before.copied);
            min_retained = min_retained.min(after.retained_subtrees - before.retained_subtrees);
            elapsed
        }).collect();
        ms.sort_by(f64::total_cmp);
        self.line(name, &work, &ms);
        if let Some(max) = ms.last() {
            if matches!(name, "tooltip_open" | "menu_open") {
                assert_eq!(max_in_flow, 0, "{name} laid out in-flow boxes during a repetition");
            }
            let _ = writeln!(self.out, "REARCH_19K op={name} ms_max={max:.3} max_layout={max_layout} max_in_flow={max_in_flow} max_copied={max_copied} min_retained={min_retained}");
        }
        work
    }

    /// One report line; `full_restyles` and `full_layouts` are in units of the full rebuild.
    fn line(&mut self, name: &str, work: &Work, ms: &[f64]) {
        let full_restyles = work.styled as f64 / self.full.styled.max(1) as f64;
        let full_layouts = work.boxes as f64 / self.full.boxes.max(1) as f64;
        let timed = match ms { [] => String::new(), _ => format!(" ms_min={:.2} ms_median={:.2}", ms[0], ms[ms.len() / 2]) };
        let _ = writeln!(self.out, "REARCH_19K op={name} dom_nodes={} styled={} full_restyles={full_restyles:.2} boxes_laid_out={} \
            in_flow_boxes_laid_out={} fragments_copied={} reused_subtrees={} retained_subtrees={} output_fragments={} \
            full_layouts={full_layouts:.2} display_lists={} frames={} frame_style_dirty={} frame_layout_passes={} \
            forced_layouts={} style_us={} layout_us={} build_us={} reconcile_us={} js_us={} paint_us={} ms_recorded={:.1}{timed}",
            work.nodes, work.styled, work.laid_out, work.in_flow, work.copied, work.reused, work.retained, work.boxes,
            work.display_lists, work.frames, work.style_dirty, work.passes, work.forced_layouts, work.style_us, work.layout_us,
            work.build_us, work.reconcile_us, work.js_us, work.paint_us, work.ms);
    }
}

/// A task, then one rendering update at 60 Hz.
fn script(js: String) -> impl Fn(&mut Doc) {
    move |doc: &mut Doc| {
        doc.eval(&js);
        doc.advance(16);
    }
}

#[test]
fn watch_page_19k_workload_baseline() {
    let t = Instant::now();
    let html = page();
    let mut doc = Doc::load(&html, VIEW);
    let load_ms = t.elapsed().as_secs_f64() * 1e3;
    for _ in 0..3 { doc.advance(16); }
    assert_eq!(doc.page.dom().node_count(), NODES, "the watch page has exactly {NODES} DOM nodes");
    assert_eq!(doc.eval("watched.length+' '+document.querySelectorAll('yt-lockup').length+' '+document.querySelectorAll('.ct').length"),
        format!("{OBSERVED} {RECS} {COMMENTS}"));
    let boxes = doc.page.paint_tree().nodes.len();
    let items = doc.page.display_list().map_or(0, |l| l.items.len());

    // A full restyle and layout of everything is the unit the workloads are measured against.
    let full = Work::of(&mut doc, &|d: &mut Doc| d.rebuild());
    let mut report = Report { out: String::new(), full };
    let _ = writeln!(report.out, "REARCH_19K page nodes={NODES} boxes={boxes} frame_items={items} observed={OBSERVED} load_ms={load_ms:.1} \
        mode={} reps={REPS}", if cfg!(debug_assertions) { "debug-assertions" } else { "release" });
    report.line("full_rebuild", &full, &[]);
    let rendered: u64 = doc.eval("document.querySelectorAll('*').length-document.querySelectorAll('head *,#menu *,#tooltip *').length")
        .parse().unwrap();
    assert_eq!((full.styled, full.boxes), (rendered, boxes),
        "the full rebuild restyled every element outside the undisplayed head, menu and tooltip, and laid out every box");

    // (e) One second of wheel scrolling at 60 Hz, 50 px a frame, with the pointer over the list.
    let hits = |doc: &mut Doc| doc.eval("ioHits+' '+roHits");
    let before = hits(&mut doc);
    let scroll = Work::of(&mut doc, &|doc: &mut Doc| for _ in 0..60 {
        doc.input(WebInputEvent::Wheel { x: 400., y: 500., dx: 0., dy: 50. });
        doc.advance(16);
    });
    report.line("scroll_60hz_sweep", &scroll, &[]);
    let _ = writeln!(report.out, "REARCH_19K op=scroll_60hz_sweep observer_callbacks io+ro before={before} after={}", hits(&mut doc));
    assert!(scroll.frames >= 60 && doc.eval("scrollY") == "3000", "every wheel frame was presented");

    // (c) One class on one element: a like on a comment in view, which a rule only that element
    // matches restyles, and a theme class on the root that descendant rules everywhere depend on.
    doc.eval("window.like=document.elementFromPoint(400,400).closest('.ct').querySelector('.lk')");
    let scoped = report.workload(&mut doc, "toggle_scoped", &script("like.classList.add('liked')".into()),
        &script("like.classList.remove('liked')".into()));
    assert!(scoped.styled < 10 && scoped.boxes == 0 && scoped.laid_out == 0, "a like restyles the button alone and lays out nothing");
    report.workload(&mut doc, "toggle_broad", &script("document.documentElement.classList.add('dark')".into()),
        &script("document.documentElement.classList.remove('dark')".into()));

    // (b) One thread inserted at the front, in the middle and at the end of the list.
    for (i, (name, at)) in [("insert_front", "l.firstElementChild"), ("insert_middle", "l.children[394]"), ("insert_end", "null")]
        .into_iter().enumerate() {
        let id = 20000 + i;
        let insert = report.workload(&mut doc, name, &script(format!("var l=document.getElementById('list'),t=document.createElement('template');\
            t.innerHTML=comment({id});l.insertBefore(t.content.firstChild,{at})")), &script(format!("document.getElementById('c{id}').remove()")));
        assert!(insert.styled * 100 < report.full.styled, "{name} restyles the new thread, not the list ({} elements)", insert.styled);
        // A fallback must not build the list once locally and again for the document.
        assert!(insert.boxes * 10 < report.full.boxes * 11, "{name} lays out {} boxes, a full layout is {}", insert.boxes, report.full.boxes);
        assert_eq!((insert.retained, insert.copied), (COMMENTS + i, 0), "{name} must preserve existing threads in place");
    }

    // (a) A continuation of 100 comment threads, 2,000 nodes, appended to the list.
    let append = report.workload(&mut doc, "append_2000_nodes",
        &script("var l=document.getElementById('list'),h='';for(var i=0;i<100;i++)h+=comment(10000+i);l.insertAdjacentHTML('beforeend',h)".into()),
        &script("var l=document.getElementById('list');for(var i=0;i<100;i++)l.lastElementChild.remove()".into()));
    assert!(append.boxes * 10 < report.full.boxes * 12, "the append lays out {} boxes, a full layout is {}", append.boxes, report.full.boxes);
    assert_eq!((append.retained, append.copied), (COMMENTS + 3, 0));
    assert_eq!(doc.eval("document.querySelectorAll('#list>.ct').length"), (COMMENTS + 103).to_string(),
        "the three inserted and 100 appended threads are in the list");

    // (d) An anchored tooltip and a fixed menu open at the top of the page.
    doc.eval("scrollTo(0,0)");
    doc.advance(16);
    let tooltip = report.workload(&mut doc, "tooltip_open", &script("document.getElementById('tooltip').classList.add('open')".into()),
        &script("document.getElementById('tooltip').classList.remove('open')".into()));
    assert_eq!(tooltip.in_flow, 0, "an anchored tooltip leaves normal flow in place");
    let menu = report.workload(&mut doc, "menu_open", &script("document.getElementById('menu').classList.add('open')".into()),
        &script("document.getElementById('menu').classList.remove('open')".into()));
    assert_eq!(menu.in_flow, 0, "a fixed menu leaves normal flow in place");

    // The scrolled, incremental document against a full rebuild of its own DOM: boxes, paint
    // order, hits, pixels, and the observed elements' rectangles.
    doc.eval("scrollTo(0,4000);var l=document.getElementById('list');l.insertBefore(l.lastElementChild,l.children[10]);\
        document.querySelector('#c401 .lk').classList.add('liked')");
    doc.advance(16);
    // Over the masthead, the open menu, the comments and the sticky sidebar.
    let points: Vec<Point> = [30., 200., 560.].into_iter().flat_map(|y| [120., 460., 800., 1140.].map(|x| Point::new(x, y))).collect();
    let rects = "watched.map(function(e){var r=e.getBoundingClientRect();return e.id+' '+r.x+' '+r.y+' '+r.width+' '+r.height}).join('\\n')";
    let lines = |s: String| s.lines().map(str::to_owned).collect::<Vec<_>>();
    let t = Instant::now();
    let (live, live_rects) = (doc.canon(&points), lines(doc.eval(rects)));
    doc.rebuild();
    let drift = live.assert_same(&doc.canon(&points), "19k page after the workloads")
        + same_lines(&live_rects, &lines(doc.eval(rects)), "19k page after the workloads", "observed rectangles");
    assert_eq!(drift, 0, "19k page after the workloads");
    let _ = writeln!(report.out, "REARCH_19K equivalence after workloads: equal at 1/64 px, {drift} lines differ below it, \
        check_ms={:.1}", t.elapsed().as_secs_f64() * 1e3);
    eprint!("{}", report.out);
}
