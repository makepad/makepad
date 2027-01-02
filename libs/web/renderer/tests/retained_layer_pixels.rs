//! Compare completed GPU frames with a fresh painting of the same display list.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]
#![forbid(unsafe_code)]

use makepad_web_renderer::{wt, CompositorFrame, DisplayListPainter, WebResourceStore, WebSurface};
use makepad_widgets::makepad_draw::makepad_platform::makepad_hal::{backend_id, device_kind, open_flags, Hal, HalInfo, OpenReq};
use makepad_widgets::makepad_draw::*;
use makepad_widgets::Widget;
use std::{cell::{RefCell, RefMut}, rc::Rc, sync::Arc, time::{Duration, Instant}};
use wt::{BorderRadii, Color, DisplayItem, DisplayItem::*, Point, Rect, Size};

const CANVAS: wt::CanvasHandle = wt::CanvasHandle(1);
const OVERLAY: wt::CanvasHandle = wt::CanvasHandle(2);
const ICON: wt::SvgHandle = wt::SvgHandle(1);
const VIEW: Size = Size::new(160., 112.);
const TRIANGLE: &str = "<svg viewBox='0 0 80 80' width='80' height='80'><path fill='white' d='M5,5 L75,5 L40,75 Z'/></svg>";
const SQUARE: &str = "<svg viewBox='0 0 80 80' width='80' height='80'><rect fill='white' x='8' y='12' width='56' height='48'/></svg>";

struct Scene {
    _window: WindowHandle,
    pass: DrawPass,
    draws: DrawList2d,
    painter: DisplayListPainter,
    store: WebResourceStore,
    surface: Option<WebSurface>,
    recordings: usize,
    exports: Vec<RenderTarget>,
    glow: f32,
    crossfade: f32,
    hover: bool,
    controls: f32,
    caption: &'static str,
    stop: f32,
    inset: f32,
    scroll: f32,
    viewport: Size,
    dpi: f64,
    origin: Vec2d,
    align_after_paint: bool,
    /// Drawn in place of `page` when set.
    fixed: Option<wt::DisplayList>,
}

impl Scene {
    fn new(cx: &mut Cx) -> Self {
        let painter = cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            makepad_web_renderer::script_mod(vm);
            DisplayListPainter::script_new_with_default(vm)
        });
        let mut window = WindowHandle::new(cx);
        window.configure_window(cx, dvec2(VIEW.width.into(), VIEW.height.into()), dvec2(0., 0.), false, "Web layers".into());
        let pass = DrawPass::new(cx);
        window.set_pass(cx, &pass);
        let mut store = WebResourceStore::new();
        store.put_svg(ICON, TRIANGLE).unwrap();
        store.put_rgba(cx, CANVAS, 1, 1, &[238, 81, 52, 255]);
        store.put_rgba(cx, OVERLAY, 1, 1, &[30, 255, 96, 180]);
        Self { _window: window, pass, draws: DrawList2d::new(cx), painter, store, surface: None, recordings: 0, exports: Vec::new(),
            glow: 0.4, crossfade: 0.2, hover: false, controls: 0.9, caption: "AB", stop: 0.37, inset: 0.,
            scroll: 0., viewport: VIEW, dpi: 1., origin: dvec2(0., 0.), align_after_paint: false, fixed: None }
    }

    fn page(&self) -> wt::DisplayList {
        let mut list = wt::DisplayList::new(self.viewport, Size::new(160., 320.), Color::rgb(18, 32, 48));
        list.push(PushScroll { id: wt::ScrollId(0), offset: Point::new(0., self.scroll) });
        let fill = |rect, color| FillRect { rect, color, radii: BorderRadii::all(3.) };
        let glow = Rect::new(8., 10., 56., 32.);
        list.items.extend([
            PushOpacity(self.glow), DisplayItem::push_filter(glow, vec![wt::FilterOp::Blur(2.)]),
            DrawCanvas { rect: glow, canvas: CANVAS },
            PushOpacity(self.crossfade), DrawCanvas { rect: glow, canvas: OVERLAY }, PopOpacity,
            PopFilter, PopOpacity,
        ]);
        // The exclusion blend reads the isolated group, all inside one masked subtree.
        let bounds = Rect::new(76., 8., 68., 36.);
        list.items.extend([
            PushOpacity(self.controls), PushMask { bounds },
            PushGroup { blend: wt::BlendMode::Normal, isolate: true }, fill(bounds, Color::rgb(42, 93, 196)),
            PushGroup { blend: wt::BlendMode::Exclusion, isolate: false },
            wt::FormControlData { rect: bounds, font_size: 12., disabled: false, face: true, accent: None,
                ink: Color::BLACK, kind: wt::FormControlKind::Range { value: 0.65, focused: self.hover, active: self.hover } }.into(),
            PopGroup, PopGroup, MaskSource { luminance: false }, fill(bounds, Color::WHITE), PopMask, PopOpacity,
        ]);
        // Solid and gradient backgrounds with non-repeating, direct SVG masks.
        for (x, gradient) in [(8., false), (56., true)] {
            let rect = Rect::new(x, 58., 40., 40.);
            list.push(PushMask { bounds: rect });
            list.push(if gradient {
                DisplayItem::fill_gradient(rect, BorderRadii::ZERO, rect, Size::ZERO, wt::GradientFill {
                    kind: wt::GradientKind::Linear { angle_deg: 109. }, repeating: false,
                    stops: vec![
                        wt::GradientStop { offset: 0., color: Color::rgb(255, 190, 56) },
                        wt::GradientStop { offset: self.stop, color: Color::rgb(255, 123, 131) },
                        wt::GradientStop { offset: 1., color: Color::rgb(0, 137, 240) },
                    ],
                })
            } else { fill(rect, Color::WHITE) });
            list.push(MaskSource { luminance: false });
            let tile = Rect::new(x + self.inset, 58., 40. - self.inset, 40. - self.inset);
            list.push(DisplayItem::fill_image(rect, BorderRadii::ZERO, tile, Size::ZERO, wt::PictureRef::Svg(ICON)));
            list.push(PopMask);
        }
        let bounds = Rect::new(104., 58., 44., 40.);
        list.push(PushMask { bounds });
        list.push_text_run(Point::new(107., 65.), 40., self.caption, &wt::FontSpec::default(), Color::WHITE, Default::default());
        list.items.extend([MaskSource { luminance: false }, fill(bounds, Color::WHITE), PopMask, PopScroll]);
        list
    }

    fn draw(&mut self, cx: &mut Cx, event: &DrawEvent) {
        let size = dvec2(VIEW.width.into(), VIEW.height.into());
        self.pass.set_size(cx, size);
        let mut draw = CxDraw::new(cx, event);
        let mut cx = Cx2d::new(&mut draw);
        cx.begin_pass(&self.pass, Some(self.dpi));
        self.draws.begin_always(&mut cx);
        cx.begin_root_turtle(size, Layout::flow_overlay());
        for (target, color) in self.exports.iter_mut().zip([vec4(1., 0., 0., 1.), vec4(0., 1., 0., 1.)]) {
            target.begin(&mut cx, color);
            target.end(&mut cx);
        }
        if let Some(surface) = &mut self.surface {
            self.recordings += 1;
            let view = surface.display_list().unwrap().viewport;
            let _ = surface.draw_walk(&mut cx, &mut Scope::empty(), Walk::fixed(view.width.into(), view.height.into()));
            assert_eq!(surface.paint_stats().layer_fallbacks, 0);
        } else {
            let page = self.fixed.clone().unwrap_or_else(|| self.page());
            let start = cx.align_list_len();
            let origin = if self.align_after_paint { dvec2(0., 0.) } else { self.origin };
            self.painter.paint(&mut cx, origin, &page, &mut self.store);
            if self.align_after_paint {
                let end = cx.align_list_len();
                cx.shift_align_entries(start, end, self.origin.x, self.origin.y);
            }
            assert_eq!((self.painter.missing_resources, self.painter.stats.layer_fallbacks), (0, 0));
        }
        cx.end_pass_sized_turtle();
        self.draws.end(&mut cx);
        cx.end_pass(&self.pass);
    }
}

fn frame(cx: &mut Cx, session: u32) -> (Vec<u8>, u64) {
    let hal = Hal::global();
    let passes = || hal.with_world(|world| world.session(session).unwrap().stats.passes);
    let before = (cx.frame_submission_serial(), passes());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let submitted = cx.frame_submission_serial();
        let complete = submitted > before.0 && cx.frame_completion_serial() == submitted;
        if complete && cx.pipelines_pending() == 0 {
            if let Some(pixels) = hal.window_pixels(session, None) {
                assert!(!pixels.rgba.is_empty());
                return (pixels.rgba, passes() - before.1);
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for a complete GPU frame");
        assert!(cx.hal_session_turn(1_000_000, submitted == before.0 || complete));
    }
}

fn assert_same(name: &str, kept: &[u8], fresh: &[u8]) {
    assert_eq!(kept.len(), fresh.len(), "{name}");
    let pixels = kept.chunks_exact(4).zip(fresh.chunks_exact(4)).filter(|(a, b)| a != b).count();
    let channels = kept.iter().zip(fresh).filter(|(a, b)| a != b).count();
    let max_delta = kept.iter().zip(fresh).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
    assert_eq!((pixels, channels, max_delta), (0, 0, 0), "{name}: differing pixels, channels, max delta");
}

fn controls_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    use wt::FormControlKind::*;
    let main = state.borrow().as_ref().unwrap().draws.id();
    let clear = wt::CanvasHandle(7);
    state.borrow_mut().as_mut().unwrap().store.put_rgba(cx, clear, 1, 1, &[0; 4]);
    let control = |x, y, w, kind, face| DisplayItem::from(wt::FormControlData {
        rect: Rect::new(x, y, w, 26.), font_size: 14., disabled: false, face, accent: None, ink: Color::WHITE, kind,
    });
    let button = |label: &str| Button { label: label.into(), pressed: false };
    for matrix in [[1., 0., 0., 1., 0.25, 0.5], [0.98, 0.1, -0.1, 0.98, 8., 0.]] {
        let render = |cx: &mut Cx, separate: bool, cover: bool| {
            let mut list = wt::DisplayList::new(VIEW, VIEW, Color::rgb(10, 19, 42));
            let clip = Rect::new(1., 1., 153., 99.);
            list.items.extend([PushClip { rect: clip, radii: BorderRadii::all(7.) }, PushTransform(matrix)]);
            let mut add = |item| {
                // A draw of another shader separates calls without changing the image.
                if separate { list.push(DrawCanvas { rect: clip, canvas: clear }); }
                list.push(item);
            };
            add(control(3., 3., 52., button("ABC"), false));
            add(control(57., 3., 48., button("Go"), false));
            add(control(108., 3., 48., button("Go"), true));
            add(control(3., 37., 80., TextInput { value: "ABCDE".into(), placeholder: String::new(),
                password: false, focused: true, caret: 2 }, true));
            add(control(93., 37., 56., Select { selected_label: "Go".into() }, true));
            add(control(1., 72., 26., Checkbox { checked: true }, true));
            add(control(35., 72., 26., Radio { checked: true }, true));
            add(control(68., 72., 82., Range { value: 0.4, focused: true, active: false }, true));
            if cover { add(control(24., 7., 35., button("Go"), true)); }
            list.items.extend([PopTransform, PopClip]);
            state.borrow_mut().as_mut().unwrap().fixed = Some(list);
            cx.redraw_list(main);
            frame(cx, session).0
        };
        let reference = render(cx, true, true);
        assert_same("control paint order", &render(cx, false, true), &reference);
        assert!(reference != render(cx, false, false), "overlapping button drew no ink");
    }
    state.borrow_mut().as_mut().unwrap().fixed = None;
}

// A centered parent moves its children after drawing. The field's overflow clip and
// the scaled background behind its floating label must travel with the glyphs.
#[test]
fn centered_input_matches_paint_at_final_origin() {
    let state = Rc::new(RefCell::new(None));
    let Some((mut cx, info)) = start_scene(&state) else { return };
    let size = Size::new(128., 48.);
    let side = Hal::global().window_pixels(info.session, None).unwrap().w as usize;
    for (paper, ink) in [(255, 31), (14, 227)] {
        let mut list = wt::DisplayList::new(size, size, Color::rgb(paper, paper, paper));
        list.items.extend([
            PushClip { rect: Rect::new(0., 0., 128., 48.), radii: BorderRadii::all(6.) },
            DisplayItem::from(wt::FormControlData {
                rect: Rect::new(4., 15., 120., 26.), font_size: 14., disabled: false, face: false, accent: None,
                ink: Color::rgb(ink, ink, ink), kind: wt::FormControlKind::TextInput {
                    value: "test@example.com".into(), placeholder: String::new(), password: false, focused: true, caret: 16,
                },
            }),
            PushTransform([0.75, 0., 0., 0.75, 0., 0.]),
            FillRect { rect: Rect::new(12., 4., 64., 12.), color: Color::rgb(ink, ink, ink), radii: BorderRadii::ZERO },
            PopTransform, PopClip,
        ]);
        let mut render = |align_after_paint| {
            {
                let mut state = state.borrow_mut();
                let scene = state.as_mut().unwrap();
                scene.fixed = Some(list.clone());
                scene.origin = dvec2(16., 32.);
                scene.align_after_paint = align_after_paint;
            }
            cx.redraw_all();
            frame(&mut cx, info.session).0
        };
        let reference = render(false);
        // Sample inside the text, away from the label and the caret at the right edge.
        let contrast = |x: usize, y: usize| reference[(y * side + x) * 4].abs_diff(paper);
        assert!((49..71).any(|y| (32..112).any(|x| contrast(x, y) > 100)), "the field must contain text");
        assert!((49..71).all(|y| (17..26).all(|x| contrast(x, y) == 0)), "scrolled text must stop at the inner edge");
        assert_same("centered text input", &render(true), &reference);
    }
    cx.hal_close_session();
}

// A 1x display draws text of up to 32 device pixels from native coverage images. Links and
// body text must show in their own colour there, upright and scaled, and above that size too.
#[test]
fn page_text_shows_in_its_own_colour_at_every_size_on_a_1x_display() {
    let state = Rc::new(RefCell::new(None));
    let Some((mut cx, info)) = start_scene(&state) else { return };
    let side = Hal::global().window_pixels(info.session, None).unwrap().w as usize;
    let link = |list: &mut wt::DisplayList, x: f32, y: f32, size_px: f32, color| {
        let font = wt::FontSpec { size_px, ..Default::default() };
        list.push_text_run(Point::new(x, y), 150., "save notes", &font, color, Default::default());
    };
    let settled = |cx: &mut Cx, list| {
        state.borrow_mut().as_mut().unwrap().fixed = Some(list);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            cx.redraw_all();
            let (pixels, _) = frame(cx, info.session);
            if !cx.pending_async_loads().iter().any(|&(kind, _)| matches!(kind, "font" | "glyph" | "resource")) { return pixels; }
            assert!(Instant::now() < deadline, "pending loads: {:?}", cx.pending_async_loads());
        }
    };
    for (paper, ink) in [([255; 3], [0, 0, 238]), ([18, 18, 18], [158, 158, 255]), ([255; 3], [200, 30, 0])] {
        let rgb = |c: [u8; 3]| Color::rgb(c[0], c[1], c[2]);
        let mut list = wt::DisplayList::new(VIEW, VIEW, rgb(paper));
        link(&mut list, 4., 2., 13., rgb(ink));
        link(&mut list, 4., 22., 18., rgb(ink));
        list.push(PushTransform([1.5, 0., 0., 1.5, 0., 0.]));
        link(&mut list, 4., 32., 14., rgb(ink));
        list.push(PopTransform);
        link(&mut list, 4., 72., 34., rgb(ink));
        let pixels = settled(&mut cx, list);
        for (name, rows) in [("13px", 2..20), ("18px", 22..46), ("14px at 1.5", 48..71), ("34px", 74..111)] {
            // The strongest pixel of the row is nearly solid ink: right colour, not just some mark.
            let off = |at: usize| (0..3).map(|c| pixels[at + c].abs_diff(ink[c]) as u32).max().unwrap();
            let best = rows.flat_map(|y| (4..150).map(move |x| (y * side + x) * 4)).map(off).min().unwrap();
            assert!(best < 48, "{name} text in {ink:?} on {paper:?}: the closest pixel is {best} away");
        }
    }
    // Baselines step by whole pixels; along the line an outline keeps the page's fraction.
    let mut at = |size, x, y| {
        let mut list = wt::DisplayList::new(VIEW, VIEW, Color::WHITE);
        link(&mut list, x, y, size, Color::BLACK);
        settled(&mut cx, list)
    };
    let small: Vec<_> = [20., 20.25, 20.5, 20.75].map(|y| at(18., 4., y)).into();
    assert!(small.windows(2).filter(|w| w[0] != w[1]).count() <= 1, "small text steps by whole pixels");
    assert!(at(34., 4., 20.) != at(34., 4.25, 20.), "large text moves along the line by fractions of a pixel");
    cx.hal_close_session();
}

fn opacity_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    let mut page = wt::DisplayList::new(VIEW, Size::new(VIEW.width, 240.), Color::rgb(10, 19, 42));
    let glow = Rect::new(8., 10., 132., 84.);
    page.items.extend([
        PushScroll { id: wt::ScrollId(0), offset: Point::ZERO },
        DisplayItem::push_filter(glow, vec![wt::FilterOp::Blur(40.)]),
        DrawCanvas { rect: glow, canvas: CANVAS },
    ]);
    let crossfade = page.items.len();
    page.items.extend([PushOpacity(0.2), DrawCanvas { rect: glow, canvas: OVERLAY }, PopOpacity, PopFilter]);
    let radii = BorderRadii::all(4.);
    let fill = |x, y| FillRect { rect: Rect::new(x, y, 34., 30.), radii, color: Color::rgba(249, 57, 91, 157) };
    let color = page.items.len();
    page.items.extend([PushOpacity(0.27), fill(8., 14.), PopOpacity]);
    let border = page.items.len();
    page.items.extend([PushOpacity(0.31), DisplayItem::border(Rect::new(104., 58., 34., 30.),
        wt::EdgeSizes::all(4.), [Color::WHITE, Color::BLACK, Color::rgba(14, 206, 79, 181), Color::rgb(248, 70, 130)],
        [wt::BorderStyle::Solid; 4], radii), PopOpacity]);
    let image = wt::ImageHandle(1);
    let photo = page.items.len();
    page.items.extend([PushOpacity(0.4), DrawImage { rect: Rect::new(56., 14., 34., 30.), image }, PopOpacity]);
    let canvas = page.items.len();
    page.items.extend([PushOpacity(0.6), DrawCanvas { rect: Rect::new(104., 14., 34., 30.), canvas: OVERLAY }, PopOpacity]);
    let layer = page.items.len();
    page.items.extend([PushOpacity(0.75), fill(32., 58.), fill(52., 64.), PopOpacity, PopScroll]);

    let main = {
        let mut scene = state.borrow_mut();
        let scene = scene.as_mut().unwrap();
        scene.painter.layers.release_all(cx);
        scene.dpi = 2.;
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        *surface.resources() = std::mem::take(&mut scene.store);
        surface.resources().put_image_rgba(cx, image, 1, 1, &[231, 112, 54, 199]).unwrap();
        surface.compositor_mut().committed = Some(CompositorFrame {
            structure_gen: 1, display_list: Arc::new(page.clone()), can_shift_scroll: true, ..Default::default()
        });
        surface.set_display_list_with_gen(cx, Rc::new(page.clone()), 1, 1.);
        scene.surface = Some(surface);
        scene.draws.id()
    };
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    let recordings = || state.borrow().as_ref().unwrap().recordings;
    let patch = |cx: &mut Cx, slot, alpha| {
        let mut surface = surface();
        let committed = surface.compositor_mut().committed.as_mut().unwrap();
        let previous = committed.structure_gen;
        committed.structure_gen += 1;
        assert!(surface.patch_display_list_opacity(cx, previous, 1., &[(slot, alpha)]));
    };
    cx.redraw_all();
    let (mut previous, _) = frame(cx, session);
    let mut captures = Vec::new();
    let before = (recordings(), cx.draw_lists[main].recording_gen);
    patch(cx, crossfade, 0.2);
    assert!(!cx.new_draw_event.will_redraw());
    assert!(cx.passes.id_iter().all(|id| !cx.passes[id].paint_dirty), "unchanged opacity dirtied a pass");

    // Keep the entire sequence on a single recording. The two downscales, horizontal
    // blur and vertical blur must follow the content pass and precede the window.
    for (name, slot, alpha, expected_passes) in [
        ("translucent box", color, 0.84, 1), ("border", border, 0.83, 1),
        ("image", photo, 0.72, 1), ("canvas", canvas, 0.18, 1),
        ("composite", layer, 0.39, 1), ("blur 0.5", crossfade, 0.5, 6),
        ("blur 0.8", crossfade, 0.8, 6), ("blur 0.3", crossfade, 0.3, 6),
    ] {
        patch(cx, slot, alpha);
        assert!(!cx.new_draw_event.will_redraw(), "{name} requested a recording");
        let (pixels, passes) = frame(cx, session);
        assert_eq!((recordings(), cx.draw_lists[main].recording_gen), before, "{name}");
        assert_eq!(passes, expected_passes, "{name}");
        assert!(pixels != previous, "{name} must reach the screen");
        page.items[slot] = PushOpacity(alpha);
        captures.push((name, page.clone(), pixels.clone()));
        previous = pixels;
    }
    cx.redraw_list(main);
    let (kept, passes) = frame(cx, session);
    assert_eq!((recordings(), passes), (before.0 + 1, 1), "both layers must hit after the patches");
    assert_same("updated cache keys", &kept, &previous);
    patch(cx, crossfade, 0.67);
    let (pixels, passes) = frame(cx, session);
    assert_eq!((recordings(), passes), (before.0 + 1, 6), "a cache hit must retain the canvas instance");
    assert!(pixels != kept);
    page.items[crossfade] = PushOpacity(0.67);
    captures.push(("blur after reuse", page.clone(), pixels));

    for (name, alpha) in [("hide", 0.), ("show", 0.5), ("stale", 0.65), ("scroll", 0.4), ("resize", 0.7)] {
        match name {
            "stale" => cx.draw_lists[main].recording_gen = cx.draw_lists[main].recording_gen.wrapping_add(1),
            "scroll" => {
                let offset = Point::new(0., 7.);
                assert!(surface().shift_active_display_list(cx, offset, 1.));
                page.items[0] = PushScroll { id: wt::ScrollId(0), offset };
            }
            "resize" => {
                page.viewport = Size::new(134., 92.);
                let mut surface = surface();
                let committed = surface.compositor_mut().committed.as_mut().unwrap();
                committed.display_list = Arc::new(page.clone());
                let generation = committed.structure_gen;
                surface.set_display_list_with_gen(cx, Rc::new(page.clone()), generation, 1.);
            }
            _ => {}
        }
        let before = recordings();
        patch(cx, color, alpha);
        assert!(cx.new_draw_event.draw_list_will_redraw(cx, main), "{name} needs a new recording");
        let (pixels, _) = frame(cx, session);
        assert_eq!(recordings(), before + 1, "{name}");
        page.items[color] = PushOpacity(alpha);
        captures.push((name, page.clone(), pixels));
    }

    // Rebuild the plan and all offscreen targets from an independent list at each step.
    for (name, reference, pixels) in captures {
        surface().release_layers(cx);
        surface().set_display_list_with_gen(cx, Rc::new(reference), 1, 1.);
        let (fresh, passes) = frame(cx, session);
        assert_eq!(passes, 7, "{name} must rebuild the group, blur chain and window");
        assert_same(name, &pixels, &fresh);
    }
}

fn promoted_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    use makepad_web_renderer::{CompositorScrollResult, LayerProperty, LayerSlot, LayoutNodeId, ScrollLayer};
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    let node = LayoutNodeId(7);
    let scroll = |y| PushScroll { id: wt::ScrollId(8), offset: Point::new(0., y) };
    let ink = |x, y| FillRect { rect: Rect::new(x, y, 24., 24.), color: Color::BLACK, radii: BorderRadii::ZERO };
    let mut list = wt::DisplayList::new(VIEW, VIEW, Color::WHITE);
    list.items.extend([
        PushScroll { id: wt::ScrollId(0), offset: Point::ZERO },
        PushClip { rect: Rect::new(0., 0., 90., 90.), radii: BorderRadii::ZERO },
        scroll(0.), PushTransform([1., 0., 0., 1., 0., 0.]), PushOpacity(0.7),
        ink(10., 36.), ink(20., 42.), PopOpacity, PopTransform, PopScroll, PopClip, PopScroll,
    ]);
    let install = |cx: &mut Cx, list: &wt::DisplayList, gen, first| {
        let mut s = surface();
        s.install_compositor_frame(cx, CompositorFrame {
            frame_rev: gen, structure_gen: gen, nav_epoch: 2, viewport: VIEW, content_size: VIEW,
            can_shift_scroll: true, overscan_rect: Rect::new(0., 0., VIEW.width, VIEW.height),
            display_list: Arc::new(list.clone()), ..Default::default()
        }, 1.);
        s.set_display_list_with_gen(cx, Rc::new(list.clone()), gen, 1.);
        let max = Point::new(0., 40.);
        assert!(s.install_compositor_layers(cx, gen, &[
            LayerSlot { node, item: first, property: LayerProperty::Scroll(ScrollLayer {
                min: Point::ZERO, max, covered_min: Point::ZERO, covered_max: max, chain: [true; 2] }) },
            LayerSlot { node, item: first + 1, property: LayerProperty::Transform },
            LayerSlot { node, item: first + 2, property: LayerProperty::Opacity },
        ]));
    };
    install(cx, &list, 100, 2);
    let (_, passes) = frame(cx, session);
    assert_eq!(passes, 2, "record the opacity layer and window");
    list.items.splice(1..1, [PushOpacity(0.4), ink(96., 8.), ink(100., 12.), PopOpacity]);
    install(cx, &list, 101, 6);
    let (before, passes) = frame(cx, session);
    assert_eq!(passes, 2, "only the new sibling and window need recording");
    let view = surface().display_list().unwrap().clone();
    let matrix = [1., 0., 0., 1., 15., 0.];
    assert!(matches!(surface().apply_compositor_scroll(cx, 40., 40., 0., 18., 1.), CompositorScrollResult::AsyncShifted { .. }));
    assert!(surface().set_layer_transform(cx, node, matrix));
    assert!(surface().set_layer_opacity(cx, node, 0.35));
    let (patched, _) = frame(cx, session);
    assert!(patched != before && Rc::ptr_eq(&view, surface().display_list().unwrap()));
    assert_eq!(view.items[6], scroll(0.));
    list.items[6] = scroll(18.);
    list.items[7] = PushTransform(matrix);
    list.items[8] = PushOpacity(0.35);
    surface().release_layers(cx);
    surface().set_display_list(cx, Rc::new(list));
    assert_same("promoted scroll, transform and alpha", &patched, &frame(cx, session).0);
}

fn scene_for(items: Vec<DisplayItem>, resources: Vec<wt::SceneResource>) -> makepad_web_renderer::SceneView {
    let block = Arc::new(wt::PaintBlock {
        block_id: wt::PaintBlockId(1), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
        property: Default::default(), local_bounds: Rect::new(0., 0., VIEW.width, VIEW.height), items,
        text: String::new(), fonts: Vec::new(), subplan_3d: None,
        resource_gens: resources.into_iter().map(|resource| wt::ResourceGenRef { resource, gen: 1 }).collect(),
    });
    scene_view(wt::Scene { viewport: VIEW, background: Color::rgb(10, 19, 42), blocks: vec![block].into(), ..Default::default() })
}

fn scene_view(scene: wt::Scene) -> makepad_web_renderer::SceneView {
    let fonts = makepad_web_paint::ShaperCatalog::new(std::array::from_fn(|_| makepad_web_paint::FontFaceBytes::empty("sans-serif")),
        makepad_web_paint::FallbackOrder::BundledFirst);
    let mut view = makepad_web_renderer::SceneView::new(1, wt::SurfaceId(1), fonts);
    view.retarget(1, 1);
    view.commit(&wt::SceneCommit {
        placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1), base_scene_rev: 0,
        new_scene_rev: 1, resource_rev: 1, render_cycle: 1, ack_scroll_seq: 0, ack_wheel_seq: 0, scroll_epoch: 0,
        delta: wt::SceneDelta::Full(Arc::new(scene)),
    }).unwrap();
    view
}

/// Export two real render targets, acquire them through the production broker,
/// and import each into an existing canvas draw. Only the producer pass changes.
fn shared_canvas_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    use wt::{GpuCanvasBacking, GpuCanvasSurface, GpuFenceToken, GpuSurfaceBroker, GpuSurfaceLease,
        GpuTextureFormat, InMemorySurfaceBroker, SurfacePlaneLayout, SurfaceProducerKind, SurfaceSlotSpec, SurfaceSlotState};
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    let recordings = || state.borrow().as_ref().unwrap().recordings;
    for _ in 0..2 {
        let mut target = RenderTarget::new(cx, "shared canvas");
        target.ensure_kept(cx, (4, 4), RenderTargetFormat::SharedBgra8);
        state.borrow_mut().as_mut().unwrap().exports.push(target);
    }
    cx.redraw_all();
    let _ = frame(cx, session);
    let targets = std::mem::take(&mut state.borrow_mut().as_mut().unwrap().exports);
    let slots = targets.iter().map(|target| SurfaceSlotSpec {
        backing_alloc: cx.shared_texture_handle(&target.texture).filter(|id| *id != 0).expect("native BGRA sharing"),
        vram_bytes: 64, width: 4, height: 4, format: GpuTextureFormat::Bgra8Unorm, layout: SurfacePlaneLayout::Bgra8,
    }).collect();
    let broker = Arc::new(InMemorySurfaceBroker::new());
    let (id, _) = broker.create_surface(9, 7, SurfaceProducerKind::WebGpu, slots).unwrap();
    let export = GpuFenceToken(cx.frame_submission_serial());
    broker.on_fence_complete(export);
    let put = |cx: &mut Cx, deferred| {
        let token = broker.acquire_for_producer(id, 7).unwrap();
        broker.submit_frame(token, export).unwrap();
        let lease = GpuSurfaceLease::acquire(broker.clone(), id, None).unwrap();
        let picture = GpuCanvasSurface {
            frame_id: token.frame_seq, width: 4, height: 4, lease: Some(lease),
            backing: GpuCanvasBacking::SharedNative { handle: token.backing_alloc, flip_y: true },
        };
        if deferred {
            surface().resources().defer_canvas_gpu(CANVAS, picture);
            assert!(surface().resources().canvas(CANVAS).is_none());
        } else {
            assert!(surface().resources().put_canvas_gpu(cx, CANVAS, picture));
        }
        token.slot
    };
    let viewport = Rect::new(0., 0., VIEW.width, VIEW.height);
    let rect = Rect::new(18., 18., 124., 76.);
    let scene = scene_for(vec![DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(4.)]),
        DrawCanvas { rect, canvas: CANVAS }, PopFilter], vec![wt::SceneResource::Surface(wt::ExternalSurfaceId::Canvas(CANVAS))]);
    surface().set_scene(cx, &scene, viewport);
    let a = put(cx, true);
    let (red, full) = frame(cx, session);
    // The first paint materialized the deferred export. Warm the effect
    // under that generation, then sample the retained tree before swapping.
    let main = state.borrow().as_ref().unwrap().draws.id();
    let hits = surface().effect_cache_stats().0.hits;
    for _ in 0..3 {
        cx.redraw_list(main);
        let (pixels, _) = frame(cx, session);
        assert_same("settled shared canvas", &red, &pixels);
    }
    assert!(surface().effect_cache_stats().0.hits > hits);
    cx.redraw_list(main);
    let (settled, cached) = frame(cx, session);
    assert_same("shared canvas cache hit", &red, &settled);
    assert_eq!(cached, 1);
    assert!(full > cached);
    let active = surface().layer_memory_stats().active_bytes;
    assert!(active > 0);
    surface().set_scroll_gesture_active(cx, false);
    assert_eq!(surface().layer_memory_stats().active_bytes, active, "a live blur survives the scroll");
    let before = recordings();
    let hold = surface().resources().canvas(CANVAS).unwrap().texture.clone();
    let b = put(cx, false);
    assert_ne!(a, b);
    surface().redraw_canvas(cx, CANVAS);
    assert!(!cx.new_draw_event.will_redraw());
    let (green, passes) = frame(cx, session);
    assert_eq!(recordings(), before);
    assert!(red != green && passes > 1, "the native slot and its blur must reach the screen");
    assert_eq!(WebResourceStore::poll_surface_retirement(cx), 1, "a texture reader is still live");
    assert!(matches!(broker.state(a), Some(SurfaceSlotState::CompositorOwned { .. })));
    assert!(!surface().retirement_beat_due(cx), "a reader alone must not wake the UI");
    drop(hold);
    assert!(surface().retirement_beat_due(cx), "no stream or script is driving another beat");
    assert_eq!(WebResourceStore::poll_surface_retirement(cx), 0);
    assert!(!surface().retirement_beat_due(cx));
    assert_eq!(broker.state(a), Some(SurfaceSlotState::Free));
    surface().release_layers(cx);
    let (fresh, _) = frame(cx, session);
    assert_same("shared native canvas after filtered rebind", &green, &fresh);
    surface().resources().remove_canvas(CANVAS);
    surface().set_display_list(cx, Rc::new(wt::DisplayList::new(VIEW, VIEW, Color::WHITE)));
    surface().set_scroll_gesture_active(cx, false);
    assert!(surface().layer_memory_stats().active_bytes > 0, "the previous recording still owns the blur");
    assert!(surface().retirement_beat_due(cx), "the closing draw will release the recording");
    let _ = frame(cx, session);
    assert_eq!(surface().layer_memory_stats().scratch_idle_bytes, 0);
    assert_eq!(WebResourceStore::poll_surface_retirement(cx), 0);
    assert!(!surface().retirement_beat_due(cx), "the final receipt returns the app to idle");
    assert_eq!(broker.state(b), Some(SurfaceSlotState::Free));
    let stats = WebResourceStore::surface_retirement_stats(cx);
    assert_eq!((stats.shown, stats.leaked_leases, stats.forced_evictions), (0, 0, 0));
    assert_eq!(stats.taken, stats.returned);
    eprintln!("native canvas: {full}->{cached}->{passes} passes, no new recording, exact fresh pixels, {stats:?}");
}

fn scene_scroll_tile_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    surface().release_layers(cx);
    let viewport = Rect::new(0., 0., VIEW.width, VIEW.height);
    let tree = wt::PropertyTree {
        transforms: vec![wt::TransformNode { key: wt::PropertyNodeKey(1), parent: None,
            op: wt::TransformOp::Scroll(wt::ScrollNodeId(0)), flattens: true, backface_hidden: false }],
        scrolls: vec![wt::ScrollNode {
            key: wt::ScrollKey { placement_id: 1, scroll_node: 0 }, parent: None, transform: None,
            container: viewport, wheel: [wt::WheelAxis::Scroll; 2], state: wt::ScrollRangeAndOffset {
                min: Point::ZERO, max: Point::new(0., 200.), offset: Point::ZERO,
            },
        }],
        ..Default::default()
    };
    let rect = Rect::new(13., 41., 87., 34.);
    let block = Arc::new(wt::PaintBlock {
        block_id: wt::PaintBlockId(1), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
        property: wt::PropertyRef { transform: Some(wt::PropertyNodeKey(1)), ..Default::default() }, local_bounds: rect,
        items: vec![FillRect { rect, color: Color::rgb(129, 10, 49), radii: BorderRadii::ZERO }],
        text: String::new(), fonts: Vec::new(), subplan_3d: None, resource_gens: Vec::new(),
    });
    let mut scene = scene_view(wt::Scene { viewport: VIEW, background: Color::WHITE,
        property_tree: Arc::new(tree), blocks: vec![block].into(), ..Default::default() });
    let paint = |cx: &mut Cx, scene: &makepad_web_renderer::SceneView| {
        surface().set_scene(cx, scene, viewport);
        frame(cx, session)
    };
    let (at_top, original) = paint(cx, &scene);
    assert!(original > 1, "the simple scroller must use a document tile");
    scene.scroll_root_to(Point::new(0., 7.)).unwrap();
    let (translated, _) = paint(cx, &scene);
    scene.scroll_root_to(Point::new(0., 18.)).unwrap();
    let (reused, passes) = paint(cx, &scene);
    assert!(at_top != translated && translated != reused);
    assert_eq!(passes, 1, "an integer scroll reuses the settled document tile");
    assert_eq!(surface().effect_cache_stats().0.hits, 1);
    surface().release_layers(cx);
    let (fresh, _) = paint(cx, &scene);
    assert_same("reused scene tile after root scroll", &reused, &fresh);
}

/// A mask's content and source are separate recordings. A clip path
/// covers the result at composition and can change independently of its ink.
fn scene_mask_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    let (image, mask, defs) = (wt::ImageHandle(19), wt::ImageHandle(20), wt::SvgHandle(21));
    let rect = Rect::new(9., 17., 62., 53.);
    let clip = Rect::new(87., 17., 62., 53.);
    let view = Rect::new(0., 0., VIEW.width, VIEW.height);
    let shape = |shape| format!("<svg xmlns='http://www.w3.org/2000/svg'><clipPath id='part' clipPathUnits='objectBoundingBox'>{shape}</clipPath></svg>");
    for luminance in [false, true] {
        let scene = scene_for(vec![
            PushMask { bounds: rect }, DrawImage { rect, image },
            MaskSource { luminance }, DrawImage { rect, image: mask }, PopMask,
            DisplayItem::push_svg_clip_path(clip, defs, "part"),
            FillRect { rect: clip, color: Color::rgb(38, 207, 176), radii: BorderRadii::ZERO }, PopClip,
        ], vec![wt::SceneResource::Image(image), wt::SceneResource::Image(mask), wt::SceneResource::Svg(defs)]);
        let paint = |cx: &mut Cx| {
            surface().set_scene(cx, &scene, view);
            cx.redraw_list(state.borrow().as_ref().unwrap().draws.id());
            frame(cx, session)
        };
        let put = |cx: &mut Cx, id, rgba: [u8; 4]| surface().resources().put_image_rgba(cx, id, 1, 1, &rgba).unwrap();
        surface().release_layers(cx);
        put(cx, image, [214, 88, 23, 228]);
        put(cx, mask, [210, 78, 196, 209]);
        surface().resources().put_svg(defs, &shape("<circle cx='.5' cy='.5' r='.5'/>")).unwrap();
        let (direct, first) = paint(cx);
        let (admitted, recorded) = paint(cx);
        let (cached, reused) = paint(cx);
        assert_same("settled mask", &admitted, &direct);
        assert_same("retained mask", &cached, &direct);
        assert_eq!((first, recorded, reused), (4, 4, 1));
        let mut last = cached;
        for (id, rgba) in [(mask, [39, 67, 33, 99]), (image, [22, 79, 231, 254])] {
            put(cx, id, rgba);
            let (changed, count) = paint(cx);
            assert!(last != changed);
            assert_eq!(count, 2, "only the replaced picture must repaint");
            let (again, _) = paint(cx);
            assert_same("re-admitted mask plane", &again, &changed);
            last = changed;
        }
        surface().resources().put_svg(defs, &shape("<rect width='.75' height='.75'/>")).unwrap();
        let (changed, count) = paint(cx);
        assert!(last != changed, "the current clip must reach the screen");
        assert_eq!(count, 1, "the clip is applied after the cached content");
        surface().release_layers(cx);
        let (fresh, all) = paint(cx);
        assert_eq!(all, first);
        assert_same("mask and clip after independent replacements", &changed, &fresh);
        eprintln!("scene mask luminance={luminance} passes={first}->{reused}, one changed picture repaints one layer");
    }
    let (a, b) = (wt::CanvasHandle(31), wt::CanvasHandle(32));
    let resource = |id| wt::SceneResource::Surface(wt::ExternalSurfaceId::Canvas(id));
    let scene = scene_for(vec![
        PushMask { bounds: rect }, DrawCanvas { rect, canvas: a },
        MaskSource { luminance: true }, DrawCanvas { rect, canvas: b }, PopMask,
    ], vec![resource(a), resource(b)]);
    let paint = |cx: &mut Cx| {
        surface().set_scene(cx, &scene, view);
        cx.redraw_list(state.borrow().as_ref().unwrap().draws.id());
        frame(cx, session)
    };
    surface().release_layers(cx);
    let put = |cx: &mut Cx, id, rgba: [u8; 4]| surface().resources().put_rgba(cx, id, 1, 1, &rgba);
    put(cx, a, [214, 88, 23, 228]);
    put(cx, b, [210, 78, 196, 209]);
    let (mut last, first) = paint(cx);
    assert_eq!(first, 3);
    let _ = paint(cx);
    let (cached, reused) = paint(cx);
    assert_eq!(reused, 1);
    assert_same("settled canvas mask", &cached, &last);
    let before = state.borrow().as_ref().unwrap().recordings;
    for (id, rgba) in [(b, [39, 67, 33, 99]), (a, [22, 79, 231, 254])] {
        put(cx, id, rgba);
        surface().redraw_canvas(cx, id);
        assert!(!cx.new_draw_event.will_redraw());
        let (changed, count) = frame(cx, session);
        assert_eq!(count, 2, "only the changing target and window");
        assert!(last != changed);
        last = changed;
    }
    assert_eq!(state.borrow().as_ref().unwrap().recordings, before);
    surface().release_layers(cx);
    let (fresh, all) = paint(cx);
    assert_eq!(first, all);
    assert_same("two canvas changes on one recording", &last, &fresh);
    for id in [a, b] { surface().resources().remove_canvas(id); }
    eprintln!("retained canvas mask passes={first}->{reused}->2->2 without page redraws");
}

fn scene_effect_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    let image = wt::ImageHandle(12);
    let view = Rect::new(0., 0., VIEW.width, VIEW.height);
    let rect = Rect::new(21., 18., 115., 69.);
    let scene = |radius| scene_for(vec![
        DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(radius)]),
        DrawImage { rect, image }, PopFilter,
    ], vec![wt::SceneResource::Image(image)]);
    let paint = |cx: &mut Cx, scene: &makepad_web_renderer::SceneView| {
        surface().set_scene(cx, scene, view);
        // An unchanged commit itself may skip recording. Exercise the
        // retained effect on an actual host repaint.
        cx.redraw_list(state.borrow().as_ref().unwrap().draws.id());
        frame(cx, session)
    };
    let original = scene(6.);
    surface().resources().put_image_rgba(cx, image, 1, 1, &[211, 57, 91, 220]).unwrap();
    let (fresh, all) = paint(cx, &original);
    assert!(all > 1);
    let (admitted, recorded) = paint(cx, &original);
    assert_eq!(recorded, all);
    assert_same("settled scene effect", &admitted, &fresh);
    let (cached, passes) = paint(cx, &original);
    assert_same("cached scene effect", &cached, &fresh);
    assert_eq!(passes, 1, "the filter must not rerun");
    let (stats, bytes) = surface().effect_cache_stats();
    assert_eq!((stats.misses, stats.inserts, stats.hits), (2, 1, 1));
    assert!(bytes > 0);
    surface().resources().put_image_rgba(cx, image, 1, 1, &[27, 159, 241, 252]).unwrap();
    let (changed, passes) = paint(cx, &original);
    assert!(passes > 1 && changed != cached, "a resource replacement invalidates the effect");
    let replacement = scene(1.);
    let (new, passes) = paint(cx, &replacement);
    assert!(passes > 1 && new != changed, "a reused block id cannot alias prior ink");
    surface().release_layers(cx);
    let (reference, _) = paint(cx, &replacement);
    assert_same("repainted effect", &new, &reference);
    eprintln!("scene effect recorded {all} passes, reused in one pass, {bytes} retained bytes, {stats:?}");

}

/// Refresh a single recording with two moving videos, one seen twice, and a
/// blurred canvas. Each submitted picture must match an independent fresh paint.
fn live_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    use wt::media::{VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};
    let surface = || RefMut::map(state.borrow_mut(), |s| s.as_mut().unwrap().surface.as_mut().unwrap());
    let recordings = || state.borrow().as_ref().unwrap().recordings;
    let main = state.borrow().as_ref().unwrap().draws.id();
    let (a, b) = (wt::VideoHandle(1), wt::VideoHandle(2));
    let rect = |x, y| Rect::new(x, y, 65., 40.);
    let ambient = rect(83., 61.);
    let mut list = wt::DisplayList::new(VIEW, VIEW, Color::rgb(10, 19, 42));
    list.items.extend([
        DrawVideo { rect: rect(8., 7.), video: a },
        DrawVideo { rect: rect(83., 7.), video: b },
        PushOpacity(0.7), DrawVideo { rect: rect(8., 61.), video: a },
        FillRect { rect: rect(10., 62.), color: Color::rgba(28, 93, 196, 60), radii: BorderRadii::all(7.) }, PopOpacity,
        DisplayItem::push_filter(ambient, vec![wt::FilterOp::Blur(6.)]),
        DrawCanvas { rect: ambient, canvas: CANVAS }, PopFilter,
    ]);
    let put = |cx: &mut Cx, s: &mut WebSurface, id: u64, redraw| {
        let v = 40 + id as u8 * 30;
        for (handle, layout, pixels) in [
            (a, VideoPixelLayout::CpuNv12, vec![v, v, v, v, 128, 128]),
            (b, VideoPixelLayout::CpuRgba8, [255 - v, 128, v, 255].repeat(4)),
        ] {
            let frame = VideoFrameSurface {
                frame_id: id, pts_ns: id as i64 * 33333333, duration_ns: 33333333,
                width: 2, height: 2, orientation: Default::default(), color: VideoColorSpace::BT709, layout,
                backing: VideoFrameBacking::CpuBytes(Arc::new(pixels)), lease: None,
            };
            assert!(s.resources().put_video_frame(cx, handle, frame));
            if redraw { s.redraw_video(cx, handle); }
        }
        s.resources().put_rgba(cx, CANVAS, 1, 1, &[v, 255 - v, 36, 255]);
        if redraw { s.redraw_canvas(cx, CANVAS); }
    };
    state.borrow_mut().as_mut().unwrap().dpi = 1.;
    let scene = scene_for(list.items, vec![
        wt::SceneResource::Surface(wt::ExternalSurfaceId::Video(a)),
        wt::SceneResource::Surface(wt::ExternalSurfaceId::Video(b)),
        wt::SceneResource::Surface(wt::ExternalSurfaceId::Canvas(CANVAS)),
    ]);
    surface().set_scene(cx, &scene, Rect::new(0., 0., VIEW.width, VIEW.height));
    put(cx, &mut surface(), 1, false);
    cx.redraw_all();
    let (fresh, _) = frame(cx, session);
    // Pipeline warm-up may already have admitted the effect. Start the
    // admission sequence with empty layers and the same live resources.
    surface().release_layers(cx);
    cx.redraw_list(main);
    let (cold, _) = frame(cx, session);
    assert_same("live picture after releasing layers", &fresh, &cold);
    // A caching sibling in the same scene block as both live videos must
    // continue to expose its binding, even once the blur itself is retained.
    cx.redraw_list(main);
    let (warm, full) = frame(cx, session);
    assert_same("live picture on admission", &cold, &warm);
    let hits = surface().effect_cache_stats().0.hits;
    cx.redraw_list(main);
    let (mut previous, cached) = frame(cx, session);
    assert_same("ambient canvas retained beside videos", &warm, &previous);
    assert!(cached < full && surface().effect_cache_stats().0.hits > hits);
    let before = (recordings(), cx.draw_lists[main].recording_gen);
    let first = surface().surface_refresh_stats();
    let mut captures = Vec::new();
    for id in 2..=5 {
        // Give the second picture a new texture name mid-stream as well as in-place uploads.
        if id == 4 { surface().resources().remove_video(b); }
        put(cx, &mut surface(), id, true);
        assert!(!cx.new_draw_event.will_redraw(), "a live picture requested a recording");
        let (pixels, passes) = frame(cx, session);
        assert!(passes > 2, "the video group, canvas blur and window all change");
        assert_eq!((recordings(), cx.draw_lists[main].recording_gen), before);
        assert!(pixels != previous, "the new picture must reach the screen");
        assert_eq!(WebResourceStore::poll_surface_retirement(cx), 0);
        captures.push((id, pixels.clone()));
        previous = pixels;
    }
    let last = surface().surface_refresh_stats();
    assert_eq!((last.rebound - first.rebound, last.draws_updated - first.draws_updated), (12, 16));
    assert_eq!(last.redraws_requested, first.redraws_requested);
    for (id, pixels) in captures {
        surface().release_layers(cx);
        put(cx, &mut surface(), id, false);
        cx.redraw_all();
        let (fresh, _) = frame(cx, session);
        assert_same("multi-video plus filtered canvas", &pixels, &fresh);
        assert_eq!(WebResourceStore::poll_surface_retirement(cx), 0);
    }
    let transfers = surface().resources().surface_table_stats();
    assert_eq!((transfers.video_cpu_uploads, transfers.video_gpu_imports), (18, 0));
    assert_eq!((transfers.video_readback_requests, transfers.video_rejected), (0, 0));
    surface().resources().remove_video(a);
    surface().resources().remove_video(b);
    surface().set_display_list(cx, Rc::new(wt::DisplayList::new(VIEW, VIEW, Color::WHITE)));
    let _ = frame(cx, session);
    let requests = cx.frame_requests();
    for red in [44, 99, 174] {
        assert!(surface().defer_canvas_upload(cx, CANVAS));
        surface().resources().defer_canvas_rgba(CANVAS, 1, 1, vec![red, 53, 200, 255]);
        assert!(surface().resources().canvas(CANVAS).is_none());
    }
    assert_eq!(cx.frame_requests(), requests, "hidden canvases do not request frames");
    let canvas = scene_for(vec![DrawCanvas { rect: ambient, canvas: CANVAS }],
        vec![wt::SceneResource::Surface(wt::ExternalSurfaceId::Canvas(CANVAS))]);
    surface().set_scene(cx, &canvas, Rect::new(0., 0., VIEW.width, VIEW.height));
    let (revealed, _) = frame(cx, session);
    surface().resources().put_rgba(cx, CANVAS, 1, 1, &[174, 53, 200, 255]);
    surface().release_layers(cx);
    let (fresh, _) = frame(cx, session);
    assert_same("only the latest hidden canvas reaches the display", &revealed, &fresh);
    surface().resources().remove_canvas(CANVAS);
    surface().set_display_list(cx, Rc::new(wt::DisplayList::new(VIEW, VIEW, Color::WHITE)));
    let _ = frame(cx, session);
    assert_eq!(WebResourceStore::poll_surface_retirement(cx), 0);
    let stats = WebResourceStore::surface_retirement_stats(cx);
    assert_eq!((stats.leaked_leases, stats.forced_evictions, stats.shown), (0, 0, 0));
    assert_eq!(stats.taken, stats.returned);
    eprintln!("live pictures: 12 refreshes, 16 recorded draws updated, 0 page redraws, 4 exact frame comparisons, {stats:?}");
}

/// The list the reference rasterizer and the GPU must draw alike: boxes, borders and clips at
/// fractional offsets, pixelated pictures, SVG clips and masks, and clips that are turned or nested.
fn reference_page(texels: wt::ImageHandle) -> wt::DisplayList {
    let mut page = wt::DisplayList::new(VIEW, VIEW, Color::WHITE);
    let fill = |x, y, w, h, color| FillRect { rect: Rect::new(x, y, w, h), color, radii: BorderRadii::ZERO };
    let (red, blue, teal) = (Color::rgb(220, 40, 30), Color::rgb(30, 60, 200), Color::rgb(0, 128, 128));
    page.push(PushScroll { id: wt::ScrollId(0), offset: Point::new(0., 1.) });
    // Boxes that share a fractional edge, translucent so that a seam or an overlap shows.
    let glass = Color::rgba(220, 40, 30, 128);
    page.items.extend([fill(4.3, 4.2, 10.4, 12.6, glass), fill(14.7, 4.2, 10.3, 12.6, glass), fill(4.3, 16.8, 20.7, 9.7, glass)]);
    // The reference joins the sides of a border where its box is before its edges are snapped, so
    // the box with a colour per side is on the grid.
    for (rect, colors) in [(Rect::new(30., 5., 24., 20.), [red, blue, teal, Color::BLACK]), (Rect::new(35.4, 9.6, 12.3, 9.2), [teal; 4])] {
        page.push(DisplayItem::border(rect, wt::EdgeSizes { top: 1., right: 2., bottom: 3., left: 1. }, colors,
            [wt::BorderStyle::Solid; 4], BorderRadii::ZERO));
    }
    page.push(wt::BoxShadowData { rect: Rect::new(62.4, 6.3, 18.2, 16.4), offset: Point::ZERO, blur: 0., spread: 2.,
        color: blue, radii: BorderRadii::ZERO, inset: false });
    page.push(wt::BoxShadowData { rect: Rect::new(86.4, 6.3, 18.2, 16.4), offset: Point::new(2., 3.), blur: 0., spread: 1.,
        color: teal, radii: BorderRadii::ZERO, inset: true });
    page.items.extend([PushClip { rect: Rect::new(110.6, 5.4, 12.3, 15.2), radii: BorderRadii::ZERO }, fill(100., 0., 50., 50., blue), PopClip]);
    // Two backgrounds under an opaque border do not show around its corners.
    let (card, round) = (Rect::new(128.4, 5.4, 26., 18.), BorderRadii::all(7.));
    page.items.extend([red, teal].map(|color| FillRect { rect: card, color, radii: round }));
    page.push(DisplayItem::border(card, wt::EdgeSizes { top: 3., right: 3., bottom: 3., left: 3. }, [blue; 4], [wt::BorderStyle::Solid; 4], round));
    // Every picture item, each texel four pixels wide.
    let at = |x| Rect::new(x, 32.4, 16., 16.);
    page.items.extend([SetImageRendering { pixelated: true }, DrawImage { rect: at(4.3), image: texels },
        DisplayItem::fill_image(Rect::new(26.3, 32.4, 40., 16.), BorderRadii::ZERO, at(26.3), Size::new(20., 0.), wt::PictureRef::Image(texels)),
        DrawCanvas { rect: at(72.3), canvas: CANVAS }, SetImageRendering { pixelated: false }]);
    // Branching named inputs, channel operations and separable blur on the same GPU surface.
    for (x, id) in [(94., "merge"), (116., "channels"), (138., "shadow")] {
        let bbox = Rect::new(x, 30., 20., 22.);
        page.items.extend([DisplayItem::push_svg_filter(bbox, bbox, wt::SvgHandle::DOC_DEFS, format!("url(#{id})"), teal),
            fill(x + 3., 36., 8., 8., red), PopFilter]);
    }
    // Each SVG reference by itself, over a box whose origin is on a pixel.
    let reference = |x: f32, id: &str, luminance| {
        let bbox = Rect::new(x, 57., 24., 24.);
        match luminance {
            None => DisplayItem::from(wt::SvgClipPathData { bbox, svg: wt::SvgHandle::DOC_DEFS, clip_id: id.into() }),
            Some(luminance) => wt::SvgMaskData { bounds: bbox, bbox, svg: wt::SvgHandle::DOC_DEFS, mask_id: id.into(), luminance }.into(),
        }
    };
    for (x, push, pop) in [
        (4., reference(4., "disc", None), PopClip), (32., reference(32., "gone", None), PopClip),
        (60., reference(60., "fade", Some(None)), PopMask), (88., reference(88., "fade", Some(Some(false))), PopMask),
        (116., reference(116., "gone", Some(None)), PopMask),
    ] {
        page.items.extend([push, fill(x, 57., 24., 24., red), fill(x + 6., 63., 24., 6., blue), pop]);
    }
    page.push(PopScroll);
    // A turned box cuts what leaves it. One draw reaches its edge: the reference cuts each by itself,
    // so that what is under another shows there. Rounded clips meet at their corners, and one shows no corner of its own.
    page.items.extend([PushTransform([0.96, 0.28, -0.28, 0.96, 10., 88.]), PushClip { rect: Rect::new(0., 0., 34., 13.), radii: BorderRadii::all(4.) },
        fill(-9., -9., 60., 40., red), fill(8., 3., 10., 7., blue), PopClip, PopTransform]);
    for (x, inner) in [(60., Rect::new(60., 85., 36., 14.)), (110., Rect::new(110., 70., 36., 60.))] {
        page.items.extend([PushClip { rect: Rect::new(x, 85., 36., 24.), radii: BorderRadii::all(9.) },
            PushClip { rect: inner, radii: BorderRadii::all(3.) }, fill(x, 80., 50., 40., teal), PopClip, PopClip]);
    }
    page
}

fn reference_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    const DEFS: &str = "<svg xmlns='http://www.w3.org/2000/svg'>\
        <filter id='merge'><feFlood flood-color='#00ff00' result='lime'/>\
        <feComposite in='lime' in2='SourceAlpha' operator='in' result='box'/><feOffset in='box' dx='5' result='move'/>\
        <feMerge><feMergeNode in='SourceGraphic'/><feMergeNode in='move'/></feMerge></filter>\
        <filter id='channels' color-interpolation-filters='sRGB'>\
        <feComponentTransfer><feFuncR type='table' tableValues='1 0'/><feFuncB type='linear' slope='0' intercept='1'/></feComponentTransfer>\
        <feColorMatrix type='saturate' values='0.5' result='tint'/><feBlend in='tint' in2='SourceGraphic' mode='screen'/></filter>\
        <filter id='shadow'><feGaussianBlur stdDeviation='1'/><feDropShadow dx='3' dy='3' stdDeviation='1' flood-color='currentColor'/></filter>\
        <clipPath id='disc' clipPathUnits='objectBoundingBox'><circle cx='.5' cy='.5' r='.5'/></clipPath>\
        <mask id='fade' maskContentUnits='objectBoundingBox'><rect width='1' height='1' fill='#888'/><rect width='.5' height='1' fill='white'/></mask></svg>";
    let texels = wt::ImageHandle(9);
    let rgba: Vec<u8> = (0..16u8).flat_map(|i| [i * 16, 255 - i * 16, if i % 2 == 0 { 255 } else { 0 }, 255]).collect();
    let page = reference_page(texels);
    let mut software = makepad_web_paint::SoftwareResources::default();
    let pixels = makepad_web_paint::RgbaFramebuffer { width: 4, height: 4, rgba: rgba.clone() };
    software.images.insert(texels, pixels.clone());
    software.canvases.insert(CANVAS, pixels);
    software.put_svg(wt::SvgHandle::DOC_DEFS, DEFS);
    let reference = makepad_web_paint::rasterize_display_list(&page, &software);
    assert_eq!(reference.pixel(107, 39), Color::rgb(0, 255, 0), "the offset must reach beyond the source");

    let main = {
        let mut scene = state.borrow_mut();
        let scene = scene.as_mut().unwrap();
        (scene.dpi, scene.surface) = (1., None);
        scene.store.put_image_rgba(cx, texels, 4, 4, &rgba).unwrap();
        scene.store.put_rgba(cx, CANVAS, 4, 4, &rgba);
        scene.store.put_svg(wt::SvgHandle::DOC_DEFS, DEFS).unwrap();
        scene.fixed = Some(page);
        scene.draws.id()
    };
    cx.redraw_all();
    let (gpu, _) = frame(cx, session);
    cx.redraw_list(main);
    let (again, _) = frame(cx, session);
    assert_same("a second paint of the references", &again, &gpu);

    // The page is in the window's first corner, a pixel of it to a pixel of the reference.
    let side = Hal::global().window_pixels(session, None).unwrap().w as usize;
    let (width, height) = (VIEW.width as usize, VIEW.height as usize);
    assert_eq!((reference.width, reference.height), (VIEW.width as u32, VIEW.height as u32));
    // One level for rounding; the antialiased rims of the disc and of its blend take a few.
    let off: Vec<_> = (0..width * height).filter_map(|i| {
        let (x, y) = (i % width, i / width);
        let (a, b) = (&gpu[(y * side + x) * 4..][..4], &reference.rgba[i * 4..][..4]);
        let allowed = if y >= 54 && x < 30 { 4 } else { 2 };
        a.iter().zip(b).any(|(a, b)| a.abs_diff(*b) > allowed).then(|| format!("({x}, {y}) is {a:?}, not {b:?}"))
    }).collect();
    assert!(off.is_empty(), "{} pixels differ from the reference: {:#?}", off.len(), &off[..off.len().min(200)]);
}

/// Render the same positions and antialiasing grids on the same GPU, once
/// with shared curve fetches and once with the independent Slug ray scans.
fn glyph_grid_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    use makepad_web_renderer::draw_web_box::DrawWebText;
    use makepad_widgets::script_eval;
    use makepad_widgets::makepad_draw::text::fonts::{get_glyph_rendering, set_glyph_rendering, GlyphRendering};
    let prior = get_glyph_rendering(cx);
    set_glyph_rendering(cx, GlyphRendering::Slug);
    let mut scalar = cx.with_vm(|vm| {
        let value = script_eval!(vm, {
            use mod.prelude.widgets_internal.*
            mod.draw.DrawWebText {
                web_parallel_grid: fn(dx: vec2, dy: vec2, grid: float) -> bool { return false }
            }
        });
        let scalar = DrawWebText::script_from_value(vm, value);
        assert!(vm.take_errors().is_empty());
        scalar
    });
    let mut probe = cx.with_vm(|vm| {
        let value = script_eval!(vm, {
            use mod.prelude.widgets_internal.*
            mod.draw.DrawWebText {
                web_grid_sum: fn(x: vec4, y: vec4, inv_px: vec2, grid: float) -> float { return 0.0 }
            }
        });
        let probe = DrawWebText::script_from_value(vm, value);
        assert!(vm.take_errors().is_empty());
        probe
    });
    let main = state.borrow().as_ref().unwrap().draws.id();
    let swap = |scalar: &mut DrawWebText| {
        let mut state = state.borrow_mut();
        let text = &mut state.as_mut().unwrap().painter.draw_text;
        assert_ne!(text.draw_vars.draw_shader_id, scalar.draw_vars.draw_shader_id);
        std::mem::swap(text, scalar);
    };
    for (grid, shift, mirror) in [(0, 0., false), (2, 0.125, false), (4, 0.25, false), (0, 0.625, false),
        (2, 0.375, true), (4, 0.875, true)] {
        let mut page = wt::DisplayList::new(VIEW, VIEW, Color::rgb(212, 231, 234));
        if mirror { page.items.push(PushTransform([-0.875, 0., 0., 1.125, VIEW.width, 0.])); }
        for (size, y, text) in [(9., 2., "A8gjlmQW 0123456789"), (12., 16., "fi Pqmn / xy% $"),
            (16., 35., "Rtg: XoYz! 89"), (29., 61., "Q8eΩig")] {
            let font = wt::FontSpec { size_px: size, ..Default::default() };
            page.push_text_run(Point::new(4. + shift, y + shift), 149., text, &font,
                Color::rgba(28, 63, 109, 238), Default::default());
        }
        if mirror { page.items.push(PopTransform); }
        {
            let mut state = state.borrow_mut();
            let scene = state.as_mut().unwrap();
            scene.fixed = Some(page);
            for text in [&mut scene.painter.draw_text, &mut scalar, &mut probe] {
                text.aa_2x2 = if grid == 2 { 1. } else { 0. };
                text.aa_4x4 = if grid == 4 { 1. } else { 0. };
            }
        }
        cx.redraw_list(main);
        let (shared, _) = frame(cx, session);
        swap(&mut scalar);
        cx.redraw_list(main);
        let (reference, _) = frame(cx, session);
        swap(&mut scalar);
        assert!(reference.chunks_exact(4).any(|p| p[0] < 128 && p[2] > 45), "no rendered text");
        assert_same("shared Slug scans", &shared, &reference);
        // Verify that this comparison really exercised the optimized shader.
        swap(&mut probe);
        cx.redraw_list(main);
        let (without_shared, _) = frame(cx, session);
        swap(&mut probe);
        let changed = shared.chunks_exact(4).zip(without_shared.chunks_exact(4)).filter(|(a, b)| a != b).count();
        assert!(changed != 0, "the rendered glyphs used no shared rays");
        eprintln!("shared and scalar Slug pixels identical, grid={grid} shift={shift} mirror={mirror} shared_pixels={changed}");
    }
    set_glyph_rendering(cx, prior);
}

/// Cell averages for the downsampled blur must include every source pixel
/// exactly once. Odd edges and single-pixel stripes expose shifts or lost taps.
fn coarse_blur_frames(cx: &mut Cx, session: u32, state: &RefCell<Option<Scene>>) {
    for sigma in [18., 39., 60., 71.] {
        // The last radius needs a second cell-reduction pass. A smaller
        // source leaves room for its entire halo in the test viewport.
        let source = if sigma > 60. { Rect::new(59., 37., 41., 31.) } else { Rect::new(13., 11., 133., 91.) };
        let mut page = wt::DisplayList::new(VIEW, VIEW, Color::WHITE);
        page.items.push(DisplayItem::push_filter(source, vec![wt::FilterOp::Blur(sigma)]));
        for x in 0..source.width as usize {
            let color = match x % 4 {
                0 => Color::rgb(38, 90, 190),
                1 => Color::rgba(217, 47, 98, 187),
                _ => Color::rgb(16, 51, 74),
            };
            let rect = Rect::new(source.x + x as f32, source.y, 1., source.height - (x % 9) as f32);
            page.items.push(FillRect { rect, color, radii: BorderRadii::ZERO });
        }
        page.items.push(PopFilter);
        let reference = makepad_web_paint::rasterize_display_list(&page, &Default::default());
        let main = {
            let mut state = state.borrow_mut();
            let scene = state.as_mut().unwrap();
            scene.fixed = Some(page);
            scene.draws.id()
        };
        cx.redraw_list(main);
        let (gpu, passes) = frame(cx, session);
        assert!(passes >= if sigma > 60. { 6 } else { 5 });
        let stride = Hal::global().window_pixels(session, None).unwrap().w as usize * 4;
        let width = VIEW.width as usize * 4;
        let max_diff = reference.rgba.chunks_exact(width).zip(gpu.chunks_exact(stride))
            .flat_map(|(expected, row)| expected.iter().zip(row))
            .map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        eprintln!("coarse blur sigma={sigma} passes={passes} maximum channel error={max_diff}");
        assert!(max_diff <= 2);
    }
}

fn start_scene(state: &Rc<RefCell<Option<Scene>>>) -> Option<(Cx, HalInfo)> {
    let events = state.clone();
    let mut cx = Cx::new(Box::new(move |cx, event| match event {
        Event::Startup => {
            *events.borrow_mut() = Some(Scene::new(cx));
            cx.redraw_all();
        }
        Event::Draw(event) => events.borrow_mut().as_mut().unwrap().draw(cx, event),
        _ => {}
    }));
    cx.init_cx_os();
    let flags = open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS;
    let mut req = OpenReq::from_env(0, flags, 1.);
    req.flags |= flags;
    if cfg!(target_os = "macos") { req.backend = backend_id::METAL; }
    let info = Hal::global().open(&req);
    if cfg!(target_os = "macos") {
        assert_eq!(info.backend, backend_id::METAL, "pixel comparisons require Metal");
    } else if std::env::var("MAKEPAD_HAL_BACKEND").as_deref() == Ok("vulkan") {
        assert_eq!(info.backend, backend_id::VULKAN, "requested native Vulkan comparison");
    } else if matches!(info.backend, backend_id::NONE | backend_id::HEADLESS) {
        if info.backend == backend_id::HEADLESS { Hal::global().close(info.session); }
        eprintln!("SKIP: no GPU for retained window pixels");
        return None;
    }
    eprintln!("pixel comparison backend={} device_kind={}", info.backend, info.device_kind);
    cx.hal_attach_session(info);
    // Let font lookups and glyphs settle, then paint their final generation before testing reuse.
    let _ = frame(&mut cx, info.session);
    let deadline = Instant::now() + Duration::from_secs(30);
    while cx.pending_async_loads().iter().any(|&(kind, _)| matches!(kind, "font" | "glyph" | "resource")) {
        assert!(Instant::now() < deadline, "pending loads: {:?}", cx.pending_async_loads());
        assert!(cx.hal_session_turn(1_000_000, true));
    }
    Some((cx, info))
}

#[test]
fn kept_subtrees_match_fresh_paints_pixel_for_pixel() {
    let state = Rc::new(RefCell::new(None));
    let Some((mut cx, info)) = start_scene(&state) else { return };
    let native_share = info.backend == backend_id::METAL
        || info.backend == backend_id::VULKAN && matches!(info.device_kind, device_kind::INTEGRATED | device_kind::DISCRETE);
    glyph_grid_frames(&mut cx, info.session, &state);
    coarse_blur_frames(&mut cx, info.session, &state);
    state.borrow_mut().as_mut().unwrap().fixed = None;
    cx.redraw_all();
    let (mut previous, _) = frame(&mut cx, info.session);
    // Let the layers leave the viewport for several paints. Their completed pictures
    // fit the budget and must still be reusable on return.
    let main = state.borrow().as_ref().unwrap().draws.id();
    state.borrow_mut().as_mut().unwrap().scroll = 160.;
    for _ in 0..3 {
        cx.redraw_list(main);
        let (away, _) = frame(&mut cx, info.session);
        assert!(away != previous, "scrolling away hid no ink");
    }
    state.borrow_mut().as_mut().unwrap().scroll = 0.;
    let mut compare = |name: &str, change: fn(&mut Scene, &mut Cx)| {
        change(state.borrow_mut().as_mut().unwrap(), &mut cx);
        cx.redraw_list(main);
        let (kept, passes) = frame(&mut cx, info.session);
        state.borrow_mut().as_mut().unwrap().painter.layers.release_all(&mut cx);
        cx.redraw_all();
        let (fresh, all_passes) = frame(&mut cx, info.session);
        assert_same(name, &kept, &fresh);
        let still = matches!(name, "steady" | "scroll under a pixel");
        assert_eq!(fresh == previous, still, "{name}: the edit must reach the screen");
        assert!(all_passes > 1, "{name}: the reference must paint offscreen layers");
        if still || name == "glow opacity" {
            assert_eq!(passes, 1, "{name}: only the window should paint");
        } else if matches!(name, "inner crossfade" | "canvas upload") {
            assert!(passes > 1 && passes < all_passes, "{name}: only the changing filter and window should paint");
        }
        previous = fresh;
    };
    compare("steady", |_, _| {});
    compare("glow opacity", |s, _| s.glow = 0.8);
    compare("inner crossfade", |s, _| s.crossfade = 0.7);
    compare("canvas upload", |s, cx| s.store.put_rgba(cx, CANVAS, 1, 1, &[25, 197, 250, 255]));
    compare("hover", |s, _| s.hover = true);
    compare("control fade", |s, _| s.controls = 0.35);
    compare("caption at same span", |s, _| s.caption = "CD");
    compare("gradient stop", |s, _| s.stop = 0.78);
    compare("SVG replacement", |s, _| { s.store.put_svg(ICON, SQUARE).unwrap(); });
    compare("tile", |s, _| s.inset = 6.);
    compare("resize", |s, _| s.viewport = Size::new(126., 92.));
    compare("DPI", |s, _| s.dpi = 2.);
    compare("scroll", |s, _| s.scroll = 4.);
    compare("scroll under a pixel", |s, _| s.scroll = 4.2);
    compare("scroll by a pixel", |s, _| s.scroll = 4.5);
    controls_frames(&mut cx, info.session, &state);
    opacity_frames(&mut cx, info.session, &state);
    promoted_frames(&mut cx, info.session, &state);
    live_frames(&mut cx, info.session, &state);
    if native_share { shared_canvas_frames(&mut cx, info.session, &state); }
    scene_effect_frames(&mut cx, info.session, &state);
    scene_mask_frames(&mut cx, info.session, &state);
    scene_scroll_tile_frames(&mut cx, info.session, &state);
    reference_frames(&mut cx, info.session, &state);
    cx.hal_close_session();
}
