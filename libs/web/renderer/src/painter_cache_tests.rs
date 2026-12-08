use super::*;
use crate::wt::{BorderRadii, CanvasHandle, Color, DisplayItem, DisplayList, FontSpec, GpuCanvasBacking,
    GpuCanvasSurface, ImageHandle, Point, Size, VideoHandle};
use crate::wt::media::{VideoColorSpace, VideoFrameBacking, VideoFrameSurface, VideoPixelLayout};
use crate::WebSurface;
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use std::rc::Rc;

fn register(vm: &mut ScriptVm) {
    makepad_widgets::script_mod(vm);
    crate::script_mod(vm);
}

#[test]
fn text_style_16_slot_cache_invalidates_on_font_and_resource_generation() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let mut cache = TextStyleCache::default();
        cache.begin_frame(1, 1);
        // Select an input for each slot, plus a distinct input that collides.
        let mut slots: [Option<FontSpec>; 16] = Default::default();
        let mut collision = None;
        for i in 0..256 {
            let font = FontSpec { families: vec![format!("family-{i}")], ..FontSpec::default() };
            let slot = crate::text_measurer::font_hash(&font) as usize & 15;
            if slots[slot].is_none() {
                slots[slot] = Some(font);
            } else {
                collision = Some((slot, font));
            }
            if collision.is_some() && slots.iter().all(Option::is_some) { break; }
        }
        let slots = slots.map(Option::unwrap);
        for font in &slots { cache.resolve_text_style(font, || fonts.style_for(&mut cx, font)); }
        cache.begin_frame(1, 1);
        for font in &slots { cache.resolve_text_style(font, || panic!("resident style missed")); }
        let (slot, other) = collision.unwrap();
        cache.resolve_text_style(&other, || fonts.style_for(&mut cx, &other));
        assert_eq!(cache.entries[slot].as_ref().unwrap().spec, other);
        for (fg, rg) in [(2, 1), (2, 2)] {
            cache.begin_frame(fg, rg);
            assert!(cache.entries.iter().all(Option::is_none));
            cache.resolve_text_style(&slots[slot], || fonts.style_for(&mut cx, &slots[slot]));
        }
    });
}

#[test]
fn web_surface_clear_releases_textures_and_resets_caches() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        let size = dvec2(80., 60.);
        pass.set_size(&mut cx, size);
        let mut draw_list = DrawList2d::new(&mut cx);
        let paint = |cx: &mut Cx, surface: &mut WebSurface, draws: &mut DrawList2d| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut cx2d = Cx2d::new(&mut draw);
            cx2d.begin_pass(&pass, None);
            draws.begin_always(&mut cx2d);
            cx2d.begin_root_turtle(size, Layout::flow_down());
            let _ = surface.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(80., 60.));
            cx2d.end_pass_sized_turtle();
            draws.end(&mut cx2d);
            cx2d.end_pass(&pass);
        };
        let mut list = DisplayList { viewport: Size::new(80., 60.), ..Default::default() };
        let rect = wt::Rect::new(0., 0., 4., 4.);
        list.items.resize(256, DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO });
        list.items.push(DisplayItem::TextRun { pos: Point::ZERO, text: "x".into(), max_width: 8.,
            font: FontSpec::default(), color: Color::BLACK, decoration: Default::default() });
        let store = surface.resources();
        let pixels = Arc::new(vec![255; 4]);
        store.put_image_rgba(&mut cx, ImageHandle(1), 1, 1, &pixels).unwrap();
        store.put_video_frame(&mut cx, VideoHandle(2), VideoFrameSurface { frame_id: 1, pts_ns: 0, duration_ns: 1,
            width: 1, height: 1, color: VideoColorSpace::BT709, layout: VideoPixelLayout::CpuRgba8,
            backing: VideoFrameBacking::CpuBytes(pixels.clone()), lease: None });
        store.put_canvas_gpu(&mut cx, CanvasHandle(3), GpuCanvasSurface { frame_id: 1, width: 1, height: 1,
            backing: GpuCanvasBacking::CpuRgba8 { pixels, flip_y: false }, lease: None });
        assert!(store.image(ImageHandle(1)).is_some() && store.canvas(CanvasHandle(3)).is_some() && store.video(VideoHandle(2)).is_some());
        surface.set_display_list(&mut cx, Rc::new(list));
        paint(&mut cx, &mut surface, &mut draw_list);
        let (painter, indexed) = surface.cache_test_state();
        assert!(indexed && painter.text_styles.entries.iter().any(Option::is_some));
        painter.plan_scratch.ops.reserve(65537);
        surface.clear_with_cx(&mut cx);
        let store = surface.resources();
        assert!(store.image(ImageHandle(1)).is_none() && store.canvas(CanvasHandle(3)).is_none() && store.video(VideoHandle(2)).is_none());
        let (painter, indexed) = surface.cache_test_state();
        assert!(!indexed && painter.plan_scratch.ops.capacity() == 0);
        assert!(painter.text_styles.entries.iter().all(Option::is_none));

        // A direct store clear between two frames reaches the painter at its next paint.
        let font = FontSpec::default();
        painter.text_styles.resolve_text_style(&font, || painter.fonts.style_for(&mut cx, &font));
        painter.plan_scratch.ops.reserve(65537);
        surface.resources().clear_with_cx(&mut cx);
        let generation = surface.resources().clear_generation();
        surface.set_display_list(&mut cx, Rc::new(DisplayList { viewport: Size::new(80., 60.), ..Default::default() }));
        paint(&mut cx, &mut surface, &mut draw_list);
        let (painter, _) = surface.cache_test_state();
        assert_eq!(painter.clear_gen, generation);
        assert!(painter.text_styles.entries.iter().all(Option::is_none) && painter.plan_scratch.ops.capacity() < 65537);
    });
}
