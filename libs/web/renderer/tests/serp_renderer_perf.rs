//! A result page at search-engine scale, drawn by the renderer: about 5,000 items with 400 text
//! runs (150 of them underlined links), rounded cards and clips, a sticky header and a fixed
//! bar, scrolled to 60 positions across the page. Prints `RENDERER_SERP_BENCH` with the
//! spatial index build, the windowed plan, the scroll shift (plain, zoomed, and a list the index
//! cannot model), the paint of a frame and its draw calls, all medians in microseconds.
//!
//! The binary counts the test thread's allocations: once warm, planning a scrolled frame
//! allocates nothing.

use makepad_web_renderer::makepad_widgets;
use makepad_web_renderer::wt::{
    BorderData, BorderRadii, BorderStyle, BoxShadowData, Color, DisplayItem, DisplayList, EdgeSizes, FontSpec, Point,
    Rect, ScrollId, Size, SvgClipPathData, SvgHandle, TextDecoration,
};
use makepad_web_renderer::{plan_windowed_into, DisplayListPainter, DisplayListSpatialIndex, PaintPlanScratch, PlanEnv,
    WebResourceStore};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use makepad_widgets::*;
use std::alloc::{GlobalAlloc, Layout as AllocLayout, System};
use std::cell::Cell;
use std::time::Instant;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

fn count() {
    // `try_with`: the allocator can run while thread-locals are torn down.
    let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: every call forwards to the system allocator unchanged; the only addition is a
// thread-local counter increment, which does not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: AllocLayout) -> *mut u8 {
        count();
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: AllocLayout) -> *mut u8 {
        count();
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: AllocLayout, n: usize) -> *mut u8 {
        count();
        System.realloc(p, l, n)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: AllocLayout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocs() -> usize {
    ALLOCS.with(|c| c.get())
}

const VIEW: Size = Size::new(1280., 900.);
const RESULTS: usize = 100;
const RESULT_H: f32 = 180.;
const TOP: f32 = 120.;
const FRAMES: usize = 60;

/// The page and the items a scroll moves: the fixed bar's and the sticky header's transforms.
struct Serp {
    list: DisplayList,
    fixed: usize,
    sticky: usize,
}

fn font(size_px: f32, weight: u16) -> FontSpec {
    FontSpec { families: FontSpec::families_from_strs(&["sans-serif"]), size_px, weight, ..Default::default() }
}

fn fill(list: &mut DisplayList, rect: Rect, color: Color, radius: f32) {
    list.push(DisplayItem::FillRect { rect, color, radii: BorderRadii::all(radius) });
}

fn border(list: &mut DisplayList, rect: Rect, color: Color, radius: f32) {
    list.push(BorderData { rect, widths: EdgeSizes::all(1.), colors: [color; 4], styles: [BorderStyle::Solid; 4],
        radii: BorderRadii::all(radius) });
}

/// `zoom` wraps the body in one scale transform; `svg_clip` puts an SVG clip-path icon in the
/// fixed bar, which leaves the spatial index unusable.
fn serp(zoom: f32, svg_clip: bool) -> Serp {
    let height = TOP + RESULTS as f32 * RESULT_H + 200.;
    let mut list = DisplayList::new(VIEW, Size::new(VIEW.width, height), Color::WHITE);
    let (title, body, small) = (font(20., 400), font(14., 400), font(12., 400));
    let link = TextDecoration { underline: true, ..Default::default() };
    let plain = TextDecoration::default();
    let (blue, ink, grey, line) = (Color::rgb(26, 13, 171), Color::rgb(32, 33, 36), Color::rgb(77, 81, 86), Color::rgb(218, 220, 224));
    list.push(DisplayItem::PushScroll { id: ScrollId(0), offset: Point::ZERO });
    if zoom != 1. {
        list.push(DisplayItem::PushTransform([zoom, 0., 0., zoom, 0., 0.]));
    }
    for r in 0..RESULTS {
        let y = TOP + r as f32 * RESULT_H;
        let card = Rect::new(160., y, 700., RESULT_H - 12.);
        list.push(BoxShadowData { rect: card, radii: BorderRadii::all(8.), offset: Point::new(0., 1.), blur: 6., spread: 0.,
            color: Color::rgba(0, 0, 0, 40), inset: false });
        fill(&mut list, card, Color::WHITE, 8.);
        border(&mut list, card, line, 8.);
        // Favicon in a round clip.
        let icon = Rect::new(176., y + 12., 26., 26.);
        list.push(DisplayItem::PushClip { rect: icon, radii: BorderRadii::all(13.) });
        fill(&mut list, icon, Color::rgb(241, 243, 244), 0.);
        list.push(DisplayItem::PopClip);
        list.push_text_run(Point::new(212., y + 12.), 400., &format!("example{r}.org › docs › page"), &small, grey, plain);
        list.push_text_run(Point::new(176., y + 44.), 640., &format!("Result {r}: a title that links to the page"), &title, blue, link);
        list.push_text_run(Point::new(176., y + 74.), 660., &format!("Snippet {r} with the words of the query in it, cut to one line."),
            &body, ink, plain);
        if r % 2 == 1 {
            let lead = "Related:";
            list.push_text_run(Point::new(176., y + 96.), 60., lead, &body, ink, plain);
            list.push_text_run(Point::new(240., y + 96.), 200., &format!("another page {r}"), &body, blue, link);
        }
        // Rating stars and sitelink chips.
        for s in 0..5 {
            fill(&mut list, Rect::new(176. + s as f32 * 14., y + 120., 12., 12.), Color::rgb(251, 188, 4), 2.);
        }
        for c in 0..8 {
            let chip = Rect::new(260. + c as f32 * 72., y + 116., 64., 20.);
            fill(&mut list, chip, Color::rgb(248, 249, 250), 10.);
            border(&mut list, chip, line, 10.);
        }
        // A thumbnail strip in a rounded clip.
        let strip = Rect::new(176., y + 140., 400., 24.);
        list.push(DisplayItem::PushClip { rect: strip, radii: BorderRadii::all(6.) });
        for t in 0..4 {
            fill(&mut list, Rect::new(176. + t as f32 * 100., y + 140., 98., 24.), Color::rgb(232, 234, 237), 0.);
        }
        list.push(DisplayItem::PopClip);
        // "People also ask" rows.
        for q in 0..4 {
            let row = Rect::new(880., y + q as f32 * 40., 300., 36.);
            fill(&mut list, row, Color::WHITE, 4.);
            border(&mut list, row, line, 4.);
            fill(&mut list, Rect::new(1150., y + q as f32 * 40. + 14., 10., 8.), grey, 1.);
        }
        fill(&mut list, Rect::new(160., y + RESULT_H - 6., 700., 1.), line, 0.);
    }
    // The sticky header: stuck at the top, so it moves with the scroll.
    let sticky = list.items.len();
    list.push(DisplayItem::PushTransform([1., 0., 0., 1., 0., 0.]));
    fill(&mut list, Rect::new(0., 0., VIEW.width, 96.), Color::WHITE, 0.);
    fill(&mut list, Rect::new(0., 95., VIEW.width, 1.), line, 0.);
    fill(&mut list, Rect::new(160., 24., 690., 46.), Color::WHITE, 23.);
    border(&mut list, Rect::new(160., 24., 690., 46.), line, 23.);
    list.push_text_run(Point::new(184., 38.), 600., "renderer fast path", &body, ink, plain);
    list.push(DisplayItem::PopTransform);
    // The fixed bar at the bottom of the viewport.
    let fixed = list.items.len();
    list.push(DisplayItem::PushTransform([1., 0., 0., 1., 0., 0.]));
    let bar = Rect::new(0., VIEW.height - 48., VIEW.width, 48.);
    list.push(BoxShadowData { rect: bar, radii: BorderRadii::ZERO, offset: Point::ZERO, blur: 8., spread: 0.,
        color: Color::rgba(0, 0, 0, 30), inset: false });
    fill(&mut list, bar, Color::rgb(248, 249, 250), 0.);
    if svg_clip {
        let icon = Rect::new(16., VIEW.height - 36., 24., 24.);
        list.push(SvgClipPathData { bbox: icon, svg: SvgHandle(1), clip_id: "c".into() });
        fill(&mut list, icon, grey, 0.);
        list.push(DisplayItem::PopClip);
    }
    list.push(DisplayItem::PopTransform);
    if zoom != 1. {
        list.push(DisplayItem::PopTransform);
    }
    list.push(DisplayItem::PopScroll);
    Serp { list, fixed, sticky }
}

impl Serp {
    /// What a compositor scroll does to the list: the root offset (scaled by the zoom), the
    /// fixed bar's translation and the sticky header's clamp, all in place.
    fn shift(&mut self, y: f32, zoom: f32) {
        let items = &mut self.list.items;
        items[0] = DisplayItem::PushScroll { id: ScrollId(0), offset: Point::new(0., y * zoom) };
        items[self.fixed] = DisplayItem::PushTransform([1., 0., 0., 1., 0., y]);
        items[self.sticky] = DisplayItem::PushTransform([1., 0., 0., 1., 0., y]);
    }
}

fn scroll_y(frame: usize) -> f32 {
    let max = TOP + RESULTS as f32 * RESULT_H + 200. - VIEW.height;
    (frame as f32 * 271.3) % max
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn micros(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e6
}

/// Median microseconds and index rebuilds of `FRAMES` scroll shifts, as `WebSurface` does them.
fn shift_series(zoom: f32, svg_clip: bool) -> (f64, usize) {
    let mut page = serp(zoom, svg_clip);
    let mut index = DisplayListSpatialIndex::build(&page.list);
    let (mut times, mut rebuilds) = (Vec::with_capacity(FRAMES), 0);
    for f in 0..FRAMES {
        let y = scroll_y(f + 1);
        let t = Instant::now();
        page.shift(y, zoom);
        // As `WebSurface` does: an index that cannot model the list stays as built.
        if index.follows_scroll_shift(&page.list.items) {
            index.apply_scroll_update(Point::new(0., y * zoom), &page.list.items);
        } else {
            index = DisplayListSpatialIndex::build(&page.list);
            rebuilds += 1;
        }
        times.push(micros(t));
    }
    (median(&mut times), rebuilds)
}

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    makepad_web_renderer::script_mod(vm);
}

#[test]
fn serp_scale_renderer_benchmark() {
    let mut page = serp(1., false);
    let items = page.list.items.len();
    let runs = page.list.text_runs().count();
    let links = page.list.text_runs().filter(|run| run.decoration.underline).count();
    let env = PlanEnv { dpi: 2., ..PlanEnv::default() };
    let viewport = Rect::new(0., 0., VIEW.width, VIEW.height);

    let mut build = Vec::with_capacity(16);
    for _ in 0..16 {
        let t = Instant::now();
        std::hint::black_box(DisplayListSpatialIndex::build(&page.list));
        build.push(micros(t));
    }
    let index = DisplayListSpatialIndex::build(&page.list);

    // Plan every position once to size the scratch, then count and time the same frames.
    let mut scratch = PaintPlanScratch::default();
    for f in 0..FRAMES {
        page.shift(scroll_y(f), 1.);
        let mut index = index.clone();
        index.apply_scroll_update(Point::new(0., scroll_y(f)), &page.list.items);
        plan_windowed_into(&page.list, &index, viewport, env, &mut scratch);
    }
    let mut index = index;
    let (mut plan, mut plan_allocs, mut drawn) = (Vec::with_capacity(FRAMES), 0, 0);
    for f in 0..FRAMES {
        let y = scroll_y(f);
        page.shift(y, 1.);
        index.apply_scroll_update(Point::new(0., y), &page.list.items);
        let (before, t) = (allocs(), Instant::now());
        plan_windowed_into(&page.list, &index, viewport, env, &mut scratch);
        plan.push(micros(t));
        plan_allocs += allocs() - before;
        drawn += scratch.stats.drawn;
    }

    let (shift_us, shift_rebuilds) = shift_series(1., false);
    let (zoom_shift_us, zoom_rebuilds) = shift_series(1.25, false);
    let (unusable_shift_us, unusable_rebuilds) = shift_series(1., true);

    on_test_cx(move || {
        let mut cx = checkout_test_cx(register);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(VIEW.width as f64, VIEW.height as f64));
        let mut draws = DrawList2d::new(&mut cx);
        let mut frame = |cx: &mut Cx, painter: &mut DisplayListPainter, list: &DisplayList, index: &DisplayListSpatialIndex| {
            let event = DrawEvent::default();
            let us = {
                let mut draw = CxDraw::new(cx, &event);
                let mut cx2d = Cx2d::new(&mut draw);
                cx2d.begin_pass(&pass, Some(2.));
                draws.begin_always(&mut cx2d);
                cx2d.begin_root_turtle(dvec2(VIEW.width as f64, VIEW.height as f64), Layout::flow_down());
                let t = Instant::now();
                painter.paint_with_index(&mut cx2d, dvec2(0., 0.), list, Some(index), &mut store);
                let us = micros(t);
                cx2d.end_pass_sized_turtle();
                draws.end(&mut cx2d);
                cx2d.end_pass(&pass);
                us
            };
            let items = &cx.draw_lists[draws.draw_list_id()].draw_items;
            let calls = (0..items.len()).filter(|&i| items[i].kind.draw_call().is_some()).count();
            (us, calls)
        };
        // Shape and cache every position once.
        for f in 0..FRAMES {
            page.shift(scroll_y(f), 1.);
            index.apply_scroll_update(Point::new(0., scroll_y(f)), &page.list.items);
            frame(&mut cx, &mut painter, &page.list, &index);
        }
        painter.profile_timing = true;
        let (mut paint, mut submit, mut calls) = (Vec::with_capacity(FRAMES), Vec::with_capacity(FRAMES), 0);
        for f in 0..FRAMES {
            page.shift(scroll_y(f), 1.);
            index.apply_scroll_update(Point::new(0., scroll_y(f)), &page.list.items);
            let (us, n) = frame(&mut cx, &mut painter, &page.list, &index);
            paint.push(us);
            submit.push(painter.last_times[1] as f64);
            calls += n;
        }
        assert!(painter.stats.drawn > 0);
        assert_eq!(plan_allocs, 0, "a warm windowed plan allocates nothing");
        assert_eq!((shift_rebuilds, zoom_rebuilds, unusable_rebuilds), (0, 0, 0), "a scroll shift never rebuilds the index");
        eprintln!("RENDERER_SERP_BENCH items={items} runs={runs} links={links} frames={FRAMES} avg_drawn={} \
            build_index_us={:.1} plan_windowed_us={:.1} plan_allocs={plan_allocs} \
            scroll_shift_us={shift_us:.2} rebuilds={shift_rebuilds} zoom_shift_us={zoom_shift_us:.2} zoom_rebuilds={zoom_rebuilds} \
            unusable_shift_us={unusable_shift_us:.2} unusable_rebuilds={unusable_rebuilds} \
            paint_us={:.1} submit_us={:.1} draw_calls_per_frame={:.1}",
            drawn / FRAMES, median(&mut build), median(&mut plan), median(&mut paint), median(&mut submit),
            calls as f64 / FRAMES as f64);
    });
}
