#![forbid(unsafe_code)]
use super::*;
use crate::wt::{BorderRadii, CanvasHandle, Color, DisplayItem, DisplayList, FontSpec, GpuCanvasBacking,
    GpuCanvasSurface, ImageHandle, PictureRef, Point, Size, VideoHandle};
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
fn live_resize_keeps_committed_ink_unscaled_and_exposes_only_the_canvas() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let canvas = Color::rgb(15, 24, 33);
        let marker = |x| DisplayItem::FillRect { rect: wt::Rect::new(x, 8., 10., 10.),
            color: Color::WHITE, radii: BorderRadii::ZERO };
        let viewport = Size::new(50., 40.);
        surface.compositor_mut().committed = Some(crate::CompositorFrame { viewport, dpi: 1., ..Default::default() });
        surface.set_display_list(&mut cx, Rc::new(DisplayList {
            viewport, content_size: viewport, background: canvas, items: vec![marker(4.), marker(65.)], ..Default::default()
        }));
        for scale in [1., 2.] {
            if scale > 1. {
                surface.compositor_mut().pinch(Point::ZERO, scale, viewport);
                surface.cache_test_state().0.invalidate_plan();
            }
            paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
            let painter = surface.cache_test_state().0;
            let ink: Vec<_> = painter.plan_scratch.ops.iter().filter_map(|op| match op {
                PlanOp::Draw(draw) => Some((draw.item, draw.transform)), _ => None,
            }).collect();
            assert_eq!(ink, [(0, Affine { a: scale, d: scale, ..Affine::IDENTITY })], "no overscan ink in the new area");
            // Inspect the actual box instances submitted to the pass.
            let shader = painter.draw_box.draw_vars.draw_shader_id.unwrap();
            let fields = &cx.draw_shaders[shader.index].mapping.instances;
            let offset = |id| fields.find(id).unwrap().offset;
            let color = premultiplied(canvas, 1.);
            let mut exposed = Vec::new();
            let items = &cx.draw_lists[draws.id()].draw_items;
            for i in 0..items.len() {
                let item = &items[i];
                if !item.draw_call().is_some_and(|c| c.draw_shader_id == shader) { continue; }
                for instance in item.instances.as_ref().unwrap().chunks_exact(fields.total_slots) {
                    let field = |id| &instance[offset(id)..offset(id) + 4];
                    if field(live_id!(color0)) != [color.x, color.y, color.z, color.w] { continue; }
                    assert_eq!(field(live_id!(xf_abcd)), [1., 0., 0., 1.]);
                    let r = field(live_id!(box_rect));
                    let p = offset(live_id!(rect_pos));
                    exposed.push((instance[p] + r[0], instance[p+1] + r[1], r[2], r[3]));
                }
            }
            assert!(exposed.contains(&(50., 0., 30., 60.)), "right edge: {exposed:?}");
            assert!(exposed.contains(&(0., 40., 50., 20.)), "bottom edge: {exposed:?}");
        }
    });
}

#[test]
fn border_thickness_snaps_to_device_pixels_at_uniform_zoom() {
    use wt::EdgeSizes;
    let widths = EdgeSizes::from_sides([0.25, 0., 1.2, 1.7]);
    assert_eq!(snap_widths(widths, 2.), EdgeSizes::from_sides([0.5, 0., 1., 1.5]));
}

#[test]
fn text_style_16_slot_cache_invalidates_on_font_and_resource_generation() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let mut cache = TextStyleCache::default();
        cache.begin_frame(1, 1, 0);
        // Select an input for each slot, plus a distinct input that collides.
        let mut slots: [Option<FontSpec>; 16] = Default::default();
        let mut collision = None;
        for i in 0..256 {
            let font = FontSpec { families: FontSpec::families_from_strs(&[&format!("family-{i}")]), ..FontSpec::default() };
            let slot = crate::text_measurer::font_hash(&font) as usize & 15;
            if slots[slot].is_none() {
                slots[slot] = Some(font);
            } else {
                collision = Some((slot, font));
            }
            if collision.is_some() && slots.iter().all(Option::is_some) { break; }
        }
        let slots = slots.map(Option::unwrap);
        for font in &slots { cache.resolve_text_style(font, None, || fonts.style_for(&mut cx, font)); }
        cache.begin_frame(1, 1, 0);
        for font in &slots { cache.resolve_text_style(font, None, || panic!("resident style missed")); }
        let (slot, other) = collision.unwrap();
        cache.resolve_text_style(&other, None, || fonts.style_for(&mut cx, &other));
        assert_eq!(cache.entries[slot].as_ref().unwrap().spec, other);
        for (fg, rg) in [(2, 1), (2, 2)] {
            cache.begin_frame(fg, rg, 0);
            assert!(cache.entries.iter().all(Option::is_none));
            cache.resolve_text_style(&slots[slot], None, || fonts.style_for(&mut cx, &slots[slot]));
        }
    });
}

#[test]
fn font_table_resolves_by_id_and_follows_generations_and_tables() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut fonts = WebFonts::new(&mut cx);
        let font = |family: &str, size_px| FontSpec { families: FontSpec::families_from_strs(&[family]), size_px, ..FontSpec::default() };
        let id = |i: usize| Some(wt::FontTableId(i as u32));
        let table = [font("a", 12.), font("b", 20.), font("a", 14.)];
        let mut cache = TextStyleCache::default();
        cache.begin_frame(1, 1, table.len());
        for (i, spec) in table.iter().enumerate() {
            cache.resolve_text_style(spec, id(i), || fonts.style_for(&mut cx, spec));
        }
        // Each font of the table has its own slot, found by its id without a hash.
        assert!(cache.entries.iter().all(Option::is_none));
        assert!(cache.table.iter().zip(&table).all(|(entry, spec)| entry.as_ref().is_some_and(|e| e.spec == *spec && e.hash.is_none())));
        cache.begin_frame(1, 1, table.len());
        for (i, spec) in table.iter().enumerate() {
            cache.resolve_text_style(spec, id(i), || panic!("resident font {i} missed"));
        }
        // An id past the table, or none, takes the hashed slots.
        cache.resolve_text_style(&table[0], id(7), || fonts.style_for(&mut cx, &table[0]));
        cache.resolve_text_style(&table[0], None, || panic!("hashed font missed"));
        assert_eq!(cache.entries.iter().flatten().count(), 1);
        // Another list's table: a font that stayed is kept, one that changed is resolved again.
        let next = [font("a", 12.), font("c", 9.)];
        cache.begin_frame(1, 1, next.len());
        assert_eq!(cache.table.len(), next.len());
        cache.resolve_text_style(&next[0], id(0), || panic!("unchanged font missed"));
        let mut resolved = false;
        cache.resolve_text_style(&next[1], id(1), || { resolved = true; fonts.style_for(&mut cx, &next[1]) });
        assert!(resolved && cache.table[1].as_ref().unwrap().spec == next[1]);
        // A new font or resource generation drops every style.
        for (fg, rg) in [(2, 1), (2, 2)] {
            cache.begin_frame(fg, rg, next.len());
            assert!(cache.table.iter().all(Option::is_none) && cache.entries.iter().all(Option::is_none));
            for (i, spec) in next.iter().enumerate() {
                cache.resolve_text_style(spec, id(i), || fonts.style_for(&mut cx, spec));
            }
        }
    });
}

fn paint_surface(cx: &mut Cx, surface: &mut WebSurface, pass: &DrawPass, draws: &mut DrawList2d, dpi: Option<f64>) {
    paint_surface_event(cx, surface, pass, draws, dpi, &DrawEvent::default());
}

fn paint_surface_event(cx: &mut Cx, surface: &mut WebSurface, pass: &DrawPass, draws: &mut DrawList2d, dpi: Option<f64>, event: &DrawEvent) {
    let mut draw = CxDraw::new(cx, event);
    let mut cx2d = Cx2d::new(&mut draw);
    cx2d.begin_pass(pass, dpi);
    draws.begin_always(&mut cx2d);
    cx2d.begin_root_turtle(dvec2(80., 60.), Layout::flow_down());
    let _ = surface.draw_walk(&mut cx2d, &mut Scope::empty(), Walk::fixed(80., 60.));
    cx2d.end_pass_sized_turtle();
    draws.end(&mut cx2d);
    cx2d.end_pass(pass);
}

#[test]
fn a_mask_with_clipped_out_content_skips_its_source_until_it_returns() {
    use DisplayItem::*;
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let rect = wt::Rect::new(8., 8., 24., 20.);
        let fill = FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO };
        for (x, slots, missing) in [(25., 0, 1), (23., 4, 2), (25., 0, 1)] {
            let items = vec![
                PushMask { bounds: rect }, PushTransform([1., 0., 0., 1., x, 0.]), fill.clone(), PopTransform,
                MaskSource { luminance: true }, PushMask { bounds: rect }, fill.clone(),
                MaskSource { luminance: false }, DrawImage { rect, image: ImageHandle(1) }, PopMask, PopMask,
                DrawImage { rect, image: ImageHandle(2) },
            ];
            surface.set_display_list(&mut cx, Rc::new(DisplayList { viewport: Size::new(80., 60.), items, ..Default::default() }));
            paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
            assert_eq!(surface.layer_memory_stats().active_slots, slots);
            assert_eq!(surface.cache_test_state().0.missing_resources, missing);
        }
    });
}

#[test]
fn scrolling_reuses_the_passes_of_a_nested_mask_until_its_image_changes() {
    use DisplayItem::*;
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let fonts = makepad_web_paint::ShaperCatalog::new(std::array::from_fn(|_| makepad_web_paint::FontFaceBytes::empty("sans-serif")),
            makepad_web_paint::FallbackOrder::BundledFirst);
        let mut view = crate::SceneView::new(1, wt::SurfaceId(1), fonts);
        view.retarget(1, 1);
        let window = wt::Rect::new(0., 0., 80., 60.);
        let rect = wt::Rect::new(8., 8., 36., 20.);
        let image = ImageHandle(7);
        let fill = FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO };
        let key = wt::PropertyNodeKey(1);
        let block = Arc::new(wt::PaintBlock {
            block_id: wt::PaintBlockId(1), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
            property: wt::PropertyRef { transform: Some(key), ..Default::default() }, local_bounds: rect,
            items: vec![
                PushMask { bounds: rect }, fill.clone(), MaskSource { luminance: false },
                PushMask { bounds: rect }, fill.clone(), MaskSource { luminance: true },
                PushGroup { blend: wt::BlendMode::Normal, isolate: true }, fill.clone(),
                PushGroup { blend: wt::BlendMode::Multiply, isolate: false },
                PushMask { bounds: rect }, DrawImage { rect, image }, MaskSource { luminance: false }, fill, PopMask,
                PopGroup, PopGroup, PopMask, PopMask,
            ],
            text: String::new(), fonts: Vec::new(), subplan_3d: None,
            resource_gens: vec![wt::ResourceGenRef { resource: wt::SceneResource::Image(image), gen: 1 }],
        });
        let tree = wt::PropertyTree { transforms: vec![wt::TransformNode {
            key, parent: None, op: wt::TransformOp::Matrix(wt::TransformValue::IDENTITY), flattens: false, backface_hidden: false,
        }], ..Default::default() };
        let scene = wt::Scene { viewport: Size::new(80., 60.), blocks: vec![block].into(), property_tree: Arc::new(tree), ..Default::default() };
        let commit = |rev, delta| wt::SceneCommit {
            placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1), base_scene_rev: rev - 1,
            new_scene_rev: rev, resource_rev: 1, render_cycle: rev, ack_scroll_seq: 0, ack_wheel_seq: 0, scroll_epoch: 0, delta,
        };
        let paint = |cx: &mut Cx, s: &mut WebSurface, view: &crate::SceneView, draws: &mut DrawList2d| {
            s.set_scene(cx, view, window);
            paint_surface(cx, s, &pass, draws, Some(2.));
            cx.new_draw_event = DrawEvent::default();
            s.effect_cache_stats().0
        };
        view.commit(&commit(1, wt::SceneDelta::Full(Arc::new(scene)))).unwrap();
        surface.resources().put_image_rgba(&mut cx, image, 1, 1, &[255; 4]).unwrap();
        paint(&mut cx, &mut surface, &view, &mut draws);
        let before = paint(&mut cx, &mut surface, &view, &mut draws);
        let passes: Vec<_> = cx.passes.id_iter().filter(|&id| id != pass.draw_pass_id() && cx.passes[id].paint_dirty).collect();
        assert!(passes.len() >= 10);
        for &id in &passes { cx.passes[id].paint_dirty = false; }
        let mut moved = wt::TransformValue::IDENTITY;
        moved.matrix[13] = -4.;
        view.commit(&commit(2, wt::SceneDelta::PropertiesOnly {
            transform_updates: vec![(key, moved)], clip_updates: Vec::new(), scroll_updates: Vec::new(),
            effect_updates: Vec::new(), anim_tracks: None,
        })).unwrap();
        let kept = paint(&mut cx, &mut surface, &view, &mut draws);
        assert_eq!((kept.hits - before.hits, kept.misses - before.misses), (2, 0), "content and complete mask source");
        let dirty = |cx: &Cx| cx.passes.id_iter().any(|id| id != pass.draw_pass_id() && cx.passes[id].paint_dirty);
        assert!(!dirty(&cx));
        let redraw = DrawEvent { redraw_all: true, ..Default::default() };
        paint_surface_event(&mut cx, &mut surface, &pass, &mut draws, Some(2.), &redraw);
        let rebuilt = surface.effect_cache_stats().0;
        assert_eq!((rebuilt.evictions - kept.evictions, rebuilt.inserts - kept.inserts), (2, 2));
        assert!(dirty(&cx));
        for id in &passes { cx.passes[*id].paint_dirty = false; }
        let reused = paint(&mut cx, &mut surface, &view, &mut draws);
        assert_eq!((reused.hits - rebuilt.hits, reused.misses - rebuilt.misses), (2, 0));
        assert!(!dirty(&cx));
        surface.resources().put_image_rgba(&mut cx, image, 1, 1, &[0, 0, 0, 255]).unwrap();
        let changed = paint(&mut cx, &mut surface, &view, &mut draws);
        assert!(changed.misses > reused.misses && dirty(&cx));
    });
}

#[test]
fn scene_effects_follow_block_identity_and_actual_image_generation() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let image = ImageHandle(5);
        let fonts = makepad_web_paint::ShaperCatalog::new(std::array::from_fn(|_| makepad_web_paint::FontFaceBytes::empty("sans-serif")),
            makepad_web_paint::FallbackOrder::BundledFirst);
        let mut view = crate::SceneView::new(1, wt::SurfaceId(1), fonts);
        view.retarget(1, 1);
        let rect = wt::Rect::new(8., 8., 44., 20.);
        let window = wt::Rect::new(0., 0., 80., 60.);
        let full = |revision, radius| {
            let block = Arc::new(wt::PaintBlock {
                block_id: wt::PaintBlockId(1), stacking_owner: wt::LayoutBoxId { slot: 1, gen: 1 },
                property: Default::default(), local_bounds: window,
                items: vec![DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(radius)]),
                    DisplayItem::DrawImage { rect, image }, DisplayItem::PopFilter],
                text: String::new(), fonts: Vec::new(), subplan_3d: None,
                resource_gens: vec![wt::ResourceGenRef { resource: wt::SceneResource::Image(image), gen: 1 }],
            });
            let scene = wt::Scene { viewport: Size::new(80., 60.), blocks: vec![block].into(), ..Default::default() };
            wt::SceneCommit {
                placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1), base_scene_rev: 0,
                new_scene_rev: revision, resource_rev: 1, render_cycle: revision, ack_scroll_seq: 0, ack_wheel_seq: 0,
                scroll_epoch: 0, delta: wt::SceneDelta::Full(Arc::new(scene)),
            }
        };
        let mut paint = |cx: &mut Cx, s: &mut WebSurface, view: &crate::SceneView| {
            s.set_scene(cx, view, window);
            paint_surface(cx, s, &pass, &mut draws, Some(1.));
            cx.new_draw_event = DrawEvent::default();
            s.effect_cache_stats()
        };
        let original = full(1, 2.);
        view.commit(&original).unwrap();
        surface.resources().put_image_rgba(&mut cx, image, 1, 1, &[210, 110, 30, 255]).unwrap();
        let (first, bytes) = paint(&mut cx, &mut surface, &view);
        assert_eq!((first.misses, first.unsettled, bytes), (1, 1, 0));
        assert_eq!(surface.scene_reuse_count(), 0);
        let (second, bytes) = paint(&mut cx, &mut surface, &view);
        assert_eq!(surface.scene_reuse_count(), 1, "same visible ink reuses the list");
        assert_eq!((second.misses, second.inserts), (2, 1));
        assert!(bytes > 0);
        let (steady, kept) = paint(&mut cx, &mut surface, &view);
        let memory = surface.layer_memory_stats();
        assert_eq!((memory.active_slots, memory.active_bytes), (3, bytes));
        assert_eq!(memory.cached_idle_bytes + memory.scratch_idle_bytes, 0);
        let painter = surface.cache_test_state().0;
        assert!(painter.draw_layer.draw_vars.texture_slots.iter().all(Option::is_none));
        assert!(painter.draw_fx.draw_vars.texture_slots.iter().all(Option::is_none));
        assert_eq!((steady.hits, kept), (1, bytes));
        view.commit(&full(2, 2.)).unwrap();
        let (replaced, _) = paint(&mut cx, &mut surface, &view);
        assert_eq!((replaced.hits, replaced.inserts, replaced.misses), (1, 1, 3), "new ink at a recycled id");
        drop(original);
        surface.resources().put_image_rgba(&mut cx, image, 1, 1, &[10, 40, 211, 255]).unwrap();
        let (changed, _) = paint(&mut cx, &mut surface, &view);
        assert_eq!((changed.hits, changed.inserts, changed.misses), (1, 1, 4));
        view.commit(&full(3, 5.)).unwrap();
        let (resized, _) = paint(&mut cx, &mut surface, &view);
        assert_eq!((resized.hits, resized.misses), (1, 5));
        let (_, held) = paint(&mut cx, &mut surface, &view);
        assert!(held > 0);
        let old = surface.resources().image(image).unwrap().texture.clone();
        surface.resources().put_image_rgba(&mut cx, image, 1, 1, &[180, 90, 15, 255]).unwrap();
        let (_, held) = paint(&mut cx, &mut surface, &view);
        assert_eq!(held, 0, "an effect retained a superseded image outside the image budget");
        assert_eq!(old.readers(), 1, "the old recording must release the source bitmap");
        surface.clear_display_list(&mut cx);
        assert_eq!(surface.effect_cache_stats().1, 0);
        assert_eq!(surface.layer_memory_stats(), crate::LayerMemoryStats::default());
    });
}

#[test]
fn embedded_input_follows_late_registration_and_the_current_list() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let child = wt::SurfaceId(12);
        let list = |x| Rc::new(DisplayList {
            viewport: Size::new(80., 60.), items: vec![DisplayItem::EmbedSurface {
                surface_id: child, rect: wt::Rect::new(x, 10., 20., 20.), clip_radii: BorderRadii::ZERO,
            }], ..Default::default()
        });
        let at = Point::new(14., 18.);
        surface.set_display_list(&mut cx, list(10.));
        assert!(surface.hit_surface(at).is_none());
        surface.resources().register_surface(child);
        assert!(surface.resources().commit_surface(child, crate::CompositorFrame {
            nav_epoch: 1, frame_rev: 1, viewport: Size::new(40., 40.), ..Default::default()
        }));
        assert_eq!(surface.hit_surface(at).map(|h| (h.id, h.point)), Some((child, Point::new(4., 8.))));
        surface.set_display_list(&mut cx, Rc::new(DisplayList::default()));
        assert!(surface.hit_surface(at).is_none());
        surface.set_display_list(&mut cx, list(30.));
        assert!(surface.hit_surface(at).is_none());
        assert_eq!(surface.hit_surface(Point::new(34., 18.)).unwrap().id, child);
        surface.resources().remove_surface(child);
        assert!(surface.hit_surface(Point::new(34., 18.)).is_none());
    });
}

#[test]
fn unchanged_layer_ack_preserves_recorded_video() {
    use wt::display_list::{CompositorLayerProp, CompositorLayerSlot};
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let video = VideoHandle(2);
        let picture = |id| VideoFrameSurface { frame_id: id, pts_ns: 0, duration_ns: 1,
            width: 1, height: 1, orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::CpuRgba8,
            backing: VideoFrameBacking::CpuBytes(Arc::new(vec![id as u8; 4])), lease: None };
        let base = Arc::new(DisplayList {
            viewport: Size::new(80., 60.),
            items: vec![DisplayItem::DrawVideo { rect: wt::Rect::new(0., 0., 32., 24.), video }],
            layer_slots: vec![CompositorLayerSlot { node: 1, item: 0, property: CompositorLayerProp::Surface }],
            ..Default::default()
        });
        let mut frame = crate::CompositorFrame {
            frame_rev: 1, structure_gen: 1, viewport: base.viewport, dpi: 1., display_list: base.clone(), ..Default::default()
        };
        surface.install_compositor_frame(&mut cx, frame.clone(), 1.);
        surface.set_display_list_with_gen(&mut cx, Rc::new((*base).clone()), 1, 1.);
        assert!(surface.install_compositor_layers(&mut cx, 1, &base.layer_slots));
        assert!(surface.resources().put_video_frame(&mut cx, video, picture(1)));
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
        cx.new_draw_event = DrawEvent::default();
        cx.passes[pass.draw_pass_id()].paint_dirty = false;
        frame.cycle_id += 1;
        surface.install_compositor_frame(&mut cx, frame.clone(), 1.);
        assert!(surface.install_compositor_layers(&mut cx, 1, &base.layer_slots));
        assert!(surface.resources().put_video_frame(&mut cx, video, picture(2)));
        surface.redraw_video(&mut cx, video);
        assert_eq!(surface.surface_refresh_stats().rebound, 1);
        assert!(!cx.new_draw_event.will_redraw() && cx.passes[pass.draw_pass_id()].paint_dirty);

        frame.display_list = Arc::new((*base).clone());
        surface.install_compositor_frame(&mut cx, frame.clone(), 1.);
        assert!(surface.install_compositor_layers(&mut cx, 1, &frame.display_list.layer_slots));
        assert!(cx.new_draw_event.will_redraw(), "a fresh list must bind even with the same generation");
        assert!(surface.cache_test_state().0.recording_root.is_none());

        paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
        cx.new_draw_event = DrawEvent::default();
        let mut zoomed = (*base).clone();
        zoomed.viewport = Size::new(160., 120.);
        zoomed.items.insert(0, DisplayItem::PushTransform([2., 0., 0., 2., 0., 0.]));
        zoomed.items.push(DisplayItem::PopTransform);
        surface.set_display_list_with_gen(&mut cx, Rc::new(zoomed), 1, 2.);
        assert!(surface.install_compositor_layers(&mut cx, 1, &frame.display_list.layer_slots));
        assert!(cx.new_draw_event.will_redraw() && surface.cache_test_state().0.recording_root.is_none());
        assert_eq!(surface.compositor().layers.overrides.zoom_slot, 1);
    });
}

#[test]
fn video_present_rebinds_only_the_recorded_quad_and_keeps_its_page() {
    use crate::wt::media::{FrameLease, FrameRelease};
    use std::sync::atomic::{AtomicU64, Ordering};
    struct Fence(AtomicU64);
    impl FrameRelease for Fence {
        fn record_gpu_read_fence(&self, value: u64) { self.0.store(value, Ordering::Relaxed); }
    }

    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let video = VideoHandle(1);
        let fence = Arc::new(Fence(AtomicU64::new(0)));
        // Record two plane bindings without submitting the frame to a GPU.
        let picture = |id| VideoFrameSurface { frame_id: id, pts_ns: 0, duration_ns: 1,
            width: 4, height: 2, orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::GpuBiplanarNv12,
            backing: VideoFrameBacking::GpuHandle { handle: id, full_chroma: false, scanout_capable: false },
            lease: Some(FrameLease::new(fence.clone())) };
        let rect = wt::Rect::new(1., 1., 48., 32.);
        let quad = DisplayItem::DrawVideo { rect, video };
        let fill = DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO };
        let list = |items| Rc::new(DisplayList { viewport: Size::new(80., 60.), items, ..Default::default() });
        let page = list(vec![
            DisplayItem::PushClip { rect, radii: BorderRadii::all(4.) }, quad.clone(), DisplayItem::PopClip,
            DisplayItem::PushOpacity(0.5), fill.clone(), fill.clone(), DisplayItem::PopOpacity,
        ]);
        let base = Arc::new((*page).clone());
        surface.set_display_list_with_gen(&mut cx, page, 1, 1.);
        surface.resources().put_video_frame(&mut cx, video, picture(1));
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
        let first = fence.0.load(Ordering::Relaxed);
        let painter = surface.cache_test_state().0;
        assert_eq!(first, 0, "recording a draw does not submit a GPU frame");
        assert!(painter.stats.layers > 0);
        let id = wt::ExternalSurfaceId::Video(video);
        let inst = *painter.layers.surface_calls(id).unwrap()[0].unwrap().draw.area.valid_instance(&cx).unwrap();
        let recorded = |cx: &Cx| {
            let list = &cx.draw_lists[inst.draw_list_id];
            let item = &list.draw_items[inst.draw_item_id];
            let call = item.draw_call().unwrap();
            let planes = [0, 1].map(|i| call.texture_slots[i].as_ref().unwrap().texture_id());
            (list.recording_gen, item.instances.as_ref().unwrap().to_vec(), planes)
        };
        let (generation, geometry, planes) = recorded(&cx);
        cx.new_draw_event = DrawEvent::default();
        cx.passes[pass.draw_pass_id()].paint_dirty = false;
        surface.resources().put_video_frame(&mut cx, video, picture(2));
        surface.redraw_video(&mut cx, video);
        assert!(!cx.new_draw_event.will_redraw() && cx.passes[pass.draw_pass_id()].paint_dirty);
        assert_eq!(fence.0.load(Ordering::Relaxed), first, "rebind has no submission serial yet");
        // Exercise the post-submit boundary with a delayed completion. The
        // earlier picture can be released at 19, even if 31 was submitted later.
        let queue = cx.global::<crate::SurfaceRetirement<crate::SurfacePicture>>().clone();
        assert_eq!(queue.poll(crate::FrameSerials { submitted: 19, completed: 18 }), 1);
        assert_eq!(fence.0.load(Ordering::Relaxed), 0);
        assert_eq!(queue.poll(crate::FrameSerials { submitted: 31, completed: 19 }), 0);
        assert_eq!(fence.0.load(Ordering::Relaxed), 19);
        let (updated, vertices, next) = recorded(&cx);
        assert_eq!((generation, geometry), (updated, vertices));
        assert!(planes[0] != next[0] && planes[1] != next[1]);
        let WebVideoTextures::BiplanarGpu { y, uv, .. } = &surface.resources().video(video).unwrap().textures else { panic!() };
        assert_eq!(next, [y.texture_id(), uv.texture_id()]);

        let fallback = |cx: &mut Cx, surface: &mut WebSurface| {
            cx.new_draw_event = DrawEvent::default();
            surface.redraw_video(cx, video);
            assert!(cx.new_draw_event.draw_list_will_redraw(cx, inst.draw_list_id));
        };
        surface.compositor_mut().committed = Some(crate::CompositorFrame {
            structure_gen: 2, display_list: base, ..Default::default()
        });
        assert!(surface.patch_display_list_opacity(&mut cx, 1, 1., &[(3, 0.6)]));
        assert_eq!(surface.cache_test_state().0.layers.surface_calls(id).unwrap().len(), 1);
        assert!(!cx.new_draw_event.will_redraw());
        cx.redraw_list(inst.draw_list_id);
        surface.resources().put_video_frame(&mut cx, video, picture(3));
        surface.redraw_video(&mut cx, video);
        assert_eq!(recorded(&cx).2, next, "let the pending page redraw take the picture");
        let mut changed = picture(4);
        changed.orientation.mirrored = true;
        surface.resources().put_video_frame(&mut cx, video, changed);
        fallback(&mut cx, &mut surface);
        let mut changed = picture(5);
        changed.color = VideoColorSpace::guess(4, 2);
        surface.resources().put_video_frame(&mut cx, video, changed);
        fallback(&mut cx, &mut surface);
        surface.resources().put_video_frame(&mut cx, video, picture(6));
        surface.resources().put_image_rgba(&mut cx, ImageHandle(3), 1, 1, &[0; 4]).unwrap();
        fallback(&mut cx, &mut surface);
        assert_eq!(recorded(&cx).2, next);
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
        let mut other = cx.with_vm(WebSurface::script_new_with_default);
        paint_surface(&mut cx, &mut other, &pass, &mut draws, None);
        fallback(&mut cx, &mut surface);
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
        surface.release_layers(&mut cx);
        fallback(&mut cx, &mut surface);
        let identity = std::array::from_fn(|i| if i % 5 == 0 { 1. } else { 0. });
        for (case, items) in [
            vec![quad.clone(), quad.clone()],
            vec![DisplayItem::PushOpacity(0.5), quad.clone(), fill.clone(), DisplayItem::PopOpacity],
            vec![quad.clone(), DisplayItem::backdrop_filter(rect, BorderRadii::ZERO, vec![wt::FilterOp::Blur(1.)])],
            vec![quad.clone(), DisplayItem::PushGroup { blend: wt::BlendMode::Multiply, isolate: false }, fill, DisplayItem::PopGroup],
            vec![DisplayItem::PushScene3D, DisplayItem::begin_plane_3d(identity, rect, false), quad.clone(),
                DisplayItem::EndPlane3D, DisplayItem::PopScene3D],
        ].into_iter().enumerate() {
            surface.set_display_list(&mut cx, list(items));
            paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
            let calls = surface.cache_test_state().0.layers.surface_calls(id).unwrap().to_vec();
            assert_eq!(calls.len(), if case == 0 { 2 } else { 1 });
            let before = surface.surface_refresh_stats();
            let picture_id = 7 + case as u64;
            WebResourceStore::poll_surface_retirement(&mut cx);
            assert!(surface.resources().put_video_frame(&mut cx, video, picture(picture_id)));
            cx.new_draw_event = DrawEvent::default();
            surface.redraw_video(&mut cx, video);
            assert!(!cx.new_draw_event.will_redraw(), "full redraw for case {case}");
            let after = surface.surface_refresh_stats();
            assert_eq!(after.rebound, before.rebound + 1, "case {case}");
            assert_eq!(after.draws_updated, before.draws_updated + calls.len() as u64);
            let WebVideoTextures::BiplanarGpu { y, uv, .. } = &surface.resources().video(video).unwrap().textures else { panic!() };
            for draw in calls {
                let area = draw.unwrap().draw.area;
                let inst = area.valid_instance(&cx).unwrap();
                let list = &cx.draw_lists[inst.draw_list_id];
                let call = list.draw_items[inst.draw_item_id].draw_call().unwrap();
                assert_eq!([0, 1].map(|i| call.texture_slots[i].as_ref().unwrap().texture_id()), [y.texture_id(), uv.texture_id()]);
                assert!(cx.passes[list.draw_pass_id.unwrap()].paint_dirty);
            }
        }
        let missing = VideoHandle(9);
        surface.set_display_list(&mut cx, list(vec![DisplayItem::DrawVideo { rect, video: missing }]));
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
        cx.new_draw_event = DrawEvent::default();
        let before = surface.surface_refresh_stats();
        surface.redraw_video(&mut cx, video);
        assert_eq!(surface.surface_refresh_stats().offscreen, before.offscreen + 1);
        assert!(!cx.new_draw_event.will_redraw());
        for n in 12..=14 {
            assert_eq!(surface.offer_video_frame(&mut cx, video, picture(n)), crate::VideoPresentation::Offscreen);
            assert!(matches!(surface.resources().video(video).unwrap().textures, WebVideoTextures::Deferred { .. }));
            assert!(!cx.new_draw_event.will_redraw());
        }
        surface.resources().put_video_frame(&mut cx, missing, picture(15));
        surface.redraw_video(&mut cx, missing);
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, inst.draw_list_id), "a missing picture must record its first draw");
        surface.set_display_list(&mut cx, list(vec![quad]));
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
        let visible = surface.resources().video(video).unwrap();
        assert_eq!(visible.frame_id, 14, "only the latest hidden frame becomes visible");
        assert!(matches!(visible.textures, WebVideoTextures::BiplanarGpu { .. }));
        let canvas = CanvasHandle(8);
        cx.new_draw_event = DrawEvent::default();
        for v in [10, 20, 30] {
            assert!(surface.defer_canvas_upload(&cx, canvas));
            surface.resources().defer_canvas_rgba(canvas, 2, 1, vec![v; 8]);
            assert!(surface.resources().canvas(canvas).is_none());
            assert!(!cx.new_draw_event.will_redraw());
        }
        surface.resources().defer_canvas_rgba(canvas, 8, 8, vec![0; 4]);
        surface.set_display_list(&mut cx, list(vec![DisplayItem::DrawCanvas { rect, canvas }]));
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, None);
        cx.new_draw_event = DrawEvent::default();
        assert!(!surface.defer_canvas_upload(&cx, canvas));
        let image = surface.resources().canvas(canvas).unwrap();
        assert_eq!((image.width, image.height), (2, 1), "the latest valid hidden canvas was uploaded");
        let id = image.texture.texture_id();
        surface.resources().put_rgba(&mut cx, canvas, 2, 1, &[45; 8]);
        surface.redraw_canvas(&mut cx, canvas);
        assert_eq!(surface.resources().canvas(canvas).unwrap().texture.texture_id(), id);
        assert!(!cx.new_draw_event.will_redraw());
    });
}

#[test]
fn video_pictures_reuse_the_plan_until_the_surface_changes() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let mut paint = |cx: &mut Cx, surface: &mut WebSurface, dpi| {
            paint_surface(cx, surface, &pass, &mut draws, Some(dpi));
            let (painter, _) = surface.cache_test_state();
            (painter.plan_scratch.resets, painter.missing_resources)
        };
        let video = VideoHandle(2);
        let picture = |id| VideoFrameSurface { frame_id: id, pts_ns: 0, duration_ns: 1,
            width: 1, height: 1, orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::CpuRgba8,
            backing: VideoFrameBacking::CpuBytes(Arc::new(vec![id as u8; 4])), lease: None };
        let list = |count| {
            let rect = wt::Rect::new(0., 0., 42., 28.);
            let mut list = DisplayList { viewport: Size::new(80., 60.), content_size: Size::new(80., 190.), ..Default::default() };
            list.items.push(DisplayItem::PushScroll { id: wt::ScrollId(0), offset: Point::ZERO });
            for _ in 0..count {
                list.items.push(DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO });
            }
            list.items.push(DisplayItem::DrawVideo { rect, video });
            list.items.push(DisplayItem::PopScroll);
            Rc::new(list)
        };
        surface.set_display_list_with_gen(&mut cx, list(256), 1, 1.);
        let (first, missing) = paint(&mut cx, &mut surface, 1.);
        assert_eq!(missing, 1);
        for id in 1..=4 {
            surface.resources().put_video_frame(&mut cx, video, picture(id));
            assert_eq!(paint(&mut cx, &mut surface, 1.), (first, 0), "resolve each picture with the original plan");
        }
        surface.resources().remove_video(video);
        assert_eq!(paint(&mut cx, &mut surface, 1.), (first, 1));
        assert_eq!(paint(&mut cx, &mut surface, 2.), (first + 1, 1), "different device pixel budget");
        surface.compositor_mut().committed = Some(crate::compositor::CompositorFrame { can_shift_scroll: true, ..Default::default() });
        let ptr = Rc::as_ptr(surface.display_list().unwrap());
        assert!(surface.shift_active_display_list(&mut cx, Point::new(0., 96.), 1.));
        assert_eq!(Rc::as_ptr(surface.display_list().unwrap()), ptr, "scroll shifts the same allocation");
        assert_eq!(paint(&mut cx, &mut surface, 2.), (first + 2, 0), "scrolled out of view");
        surface.set_display_list_with_gen(&mut cx, list(256), 1, 1.);
        assert_eq!(paint(&mut cx, &mut surface, 2.), (first + 3, 1), "scroll-only install");
        surface.set_display_list(&mut cx, list(0));
        assert_eq!(paint(&mut cx, &mut surface, 2.), (first + 4, 1), "short unindexed list");
        assert_eq!(paint(&mut cx, &mut surface, 2.), (first + 4, 1));
        surface.release_layers(&mut cx);
        assert_eq!(paint(&mut cx, &mut surface, 2.), (first + 6, 1), "release resets scratch and the next paint replans");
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
        let mut list = DisplayList { viewport: Size::new(80., 60.), ..Default::default() };
        let rect = wt::Rect::new(0., 0., 4., 4.);
        list.items.resize(256, DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO });
        list.push_text_run(Point::ZERO, 8., "x", &FontSpec::default(), Color::BLACK, Default::default());
        let store = surface.resources();
        let pixels = Arc::new(vec![255; 4]);
        store.put_image_rgba(&mut cx, ImageHandle(1), 1, 1, &pixels).unwrap();
        store.put_video_frame(&mut cx, VideoHandle(2), VideoFrameSurface { frame_id: 1, pts_ns: 0, duration_ns: 1,
            width: 1, height: 1, orientation: Default::default(), color: VideoColorSpace::BT709, layout: VideoPixelLayout::CpuRgba8,
            backing: VideoFrameBacking::CpuBytes(pixels.clone()), lease: None });
        store.put_canvas_gpu(&mut cx, CanvasHandle(3), GpuCanvasSurface { frame_id: 1, width: 1, height: 1,
            backing: GpuCanvasBacking::CpuRgba8 { pixels, flip_y: false }, lease: None });
        assert!(store.image(ImageHandle(1)).is_some() && store.canvas(CanvasHandle(3)).is_some() && store.video(VideoHandle(2)).is_some());
        surface.set_display_list(&mut cx, Rc::new(list));
        paint_surface(&mut cx, &mut surface, &pass, &mut draw_list, None);
        let (painter, indexed) = surface.cache_test_state();
        assert!(indexed && painter.text_styles.table.iter().any(Option::is_some));
        painter.plan_scratch.ops.reserve(65537);
        surface.clear_with_cx(&mut cx);
        let store = surface.resources();
        assert!(store.image(ImageHandle(1)).is_none() && store.canvas(CanvasHandle(3)).is_none() && store.video(VideoHandle(2)).is_none());
        let (painter, indexed) = surface.cache_test_state();
        assert!(!indexed && painter.plan_scratch.ops.capacity() == 0);
        assert!(painter.text_styles.entries.iter().all(Option::is_none) && painter.text_styles.table.is_empty());

        // A direct store clear between two frames reaches the painter at its next paint.
        let font = FontSpec::default();
        painter.text_styles.begin_frame(painter.text_styles.font_gen, painter.text_styles.res_gen, 1);
        painter.text_styles.resolve_text_style(&font, None, || painter.fonts.style_for(&mut cx, &font));
        painter.text_styles.resolve_text_style(&font, Some(wt::FontTableId(0)), || painter.fonts.style_for(&mut cx, &font));
        painter.plan_scratch.ops.reserve(65537);
        surface.resources().clear_with_cx(&mut cx);
        let generation = surface.resources().clear_generation();
        surface.set_display_list(&mut cx, Rc::new(DisplayList { viewport: Size::new(80., 60.), ..Default::default() }));
        paint_surface(&mut cx, &mut surface, &pass, &mut draw_list, None);
        let (painter, _) = surface.cache_test_state();
        assert_eq!(painter.clear_gen, generation);
        assert!(painter.text_styles.entries.iter().all(Option::is_none) && painter.text_styles.table.is_empty()
            && painter.plan_scratch.ops.capacity() < 65537);
    });
}

/// An uncompressed QOI frame: header, one RGBA op per pixel, end marker.
fn encode_qoi(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = b"qoif".to_vec();
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&[4, 0]);
    for px in rgba.chunks_exact(4) {
        out.push(0xff);
        out.extend_from_slice(px);
    }
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
    out
}

#[test]
fn renderer_ensure_image_reuploads_evicted_compressed_texture_on_draw() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut store = WebResourceStore::new();
        let id = ImageHandle(7);
        let qoi = encode_qoi(2, 2, &[10, 20, 30, 255].repeat(4));
        assert_eq!(store.put_encoded_image(&mut cx, id, &qoi), Ok((2, 2)));
        assert!(store.image(id).is_some(), "a fresh picture is resident");

        let size = dvec2(16., 16.);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, size);
        let mut draws = DrawList2d::new(&mut cx);
        let paint_one = |painter: &mut DisplayListPainter, cx: &mut Cx, draws: &mut DrawList2d, list: &DisplayList, store: &mut WebResourceStore| {
            let event = DrawEvent::default();
            let mut draw = CxDraw::new(cx, &event);
            let mut drawing = Cx2d::new(&mut draw);
            drawing.begin_pass(&pass, None);
            draws.begin_always(&mut drawing);
            drawing.begin_root_turtle(size, Layout::flow_down());
            painter.paint(&mut drawing, dvec2(0., 0.), list, store);
            drawing.end_pass_sized_turtle();
            draws.end(&mut drawing);
            drawing.end_pass(&pass);
        };

        let rect = wt::Rect::new(2., 2., 8., 8.);
        let fill = DisplayItem::fill_image(rect, BorderRadii::ZERO, rect, Size::ZERO, PictureRef::Image(id));
        for (expected_restores, item) in [(1, DisplayItem::DrawImage { rect, image: id }), (2, fill)] {
            // A background tab sheds the texture but keeps the compressed bytes.
            assert!(store.shed_background_memory() > 0);
            assert!(store.image(id).is_none(), "shedding evicts the texture");
            let mut list = DisplayList::new(Size::new(16., 16.), Size::new(16., 16.), Color::WHITE);
            list.push(item.clone());
            paint_one(&mut painter, &mut cx, &mut draws, &list, &mut store);
            assert_eq!(painter.missing_resources, 1, "{item:?} waited for the evicted picture to decode");
            assert!(store.image(id).is_none(), "{item:?} decoded inside its paint");
            // A paint after the worker finished uploads the picture and draws it.
            while { paint_one(&mut painter, &mut cx, &mut draws, &list, &mut store); painter.missing_resources > 0 } {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(store.image_restorations(), expected_restores);
            assert!(store.image(id).is_some(), "{item:?} leaves the picture resident again");
        }

        // An empty-tile FillImage does not trigger a pointless texture restoration.
        assert!(store.shed_background_memory() > 0);
        let mut empty_tile = DisplayList::new(Size::new(16., 16.), Size::new(16., 16.), Color::WHITE);
        empty_tile.push(DisplayItem::fill_image(rect, BorderRadii::ZERO, wt::Rect::ZERO, Size::ZERO, PictureRef::Image(id)));
        paint_one(&mut painter, &mut cx, &mut draws, &empty_tile, &mut store);
        assert_eq!(painter.missing_resources, 0);
        assert_eq!((store.image_restorations(), store.image_work_stats().pending), (2, 0));
        assert!(store.image(id).is_none(), "empty tile did not wake an evicted picture");

        // Two alternating compressed-backed images exceeding the budget do not evict each other
        // while they are on screen; once they are not, the trim brings the GPU bytes within budget.
        let (a, b) = (ImageHandle(8), ImageHandle(9));
        let qoi_a = encode_qoi(4, 4, &[1, 2, 3, 255].repeat(16));
        let qoi_b = encode_qoi(4, 4, &[4, 5, 6, 255].repeat(16));
        assert_eq!(store.put_encoded_image(&mut cx, a, &qoi_a), Ok((4, 4)));
        assert_eq!(store.put_encoded_image(&mut cx, b, &qoi_b), Ok((4, 4)));
        store.set_image_budget_bytes(4 * 4 * 4);
        assert!(store.shed_background_memory() > 0 || store.image(a).is_none());
        let before = store.image_restorations();
        let mut alt = DisplayList::new(Size::new(16., 16.), Size::new(16., 16.), Color::WHITE);
        for h in [a, b, a, b] {
            alt.push(DisplayItem::DrawImage { rect, image: h });
        }
        while { paint_one(&mut painter, &mut cx, &mut draws, &alt, &mut store); painter.missing_resources > 0 } {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(store.image_restorations() - before, 2, "each image restored once");
        paint_one(&mut painter, &mut cx, &mut draws, &alt, &mut store);
        assert_eq!((painter.missing_resources, store.image_restorations() - before), (0, 2), "the pictures on screen evicted each other");
        assert_eq!(store.image_memory_stats().resident_bytes, 2 * 4 * 4 * 4);

        // Missing image increments missing_resources cleanly.
        let mut missing = DisplayList::new(Size::new(16., 16.), Size::new(16., 16.), Color::WHITE);
        missing.push(DisplayItem::DrawImage { rect, image: ImageHandle(999) });
        paint_one(&mut painter, &mut cx, &mut draws, &missing, &mut store);
        assert_eq!(painter.missing_resources, 1);
        assert!(store.image_memory_stats().resident_bytes <= 4 * 4 * 4, "post-frame trim enforces budget");
        assert_eq!(store.initial_ui_decodes(), 3, "a paint decoded on its own thread");
    });
}

#[test]
fn installed_opacity_patch_preserves_spatial_plan_and_filter_recordings() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let rect = wt::Rect::new(10., 10., 32., 16.);
        let fill = DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO };
        let mut list = DisplayList { viewport: Size::new(80., 60.), items: vec![DisplayItem::PushOpacity(0.25),
            DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(2.)]), fill.clone(), fill.clone(),
            DisplayItem::PopFilter, DisplayItem::PopOpacity], ..Default::default() };
        list.items.resize(256, fill);
        let base = Arc::new(list.clone());
        surface.set_display_list_with_gen(&mut cx, Rc::new(list), 1, 1.);
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
        let before = surface.cache_test_state().0.plan_scratch.resets;
        let passes: Vec<_> = cx.passes.id_iter().filter(|&id| id != pass.draw_pass_id() && cx.passes[id].paint_dirty).collect();
        assert!(passes.len() >= 3);
        for &id in &passes { cx.passes[id].paint_dirty = false; }
        surface.compositor_mut().committed = Some(crate::CompositorFrame {
            structure_gen: 2, display_list: base, ..Default::default()
        });
        cx.new_draw_event = DrawEvent::default();
        cx.passes[pass.draw_pass_id()].paint_dirty = false;
        assert!(surface.patch_display_list_opacity(&mut cx, 1, 1., &[(0, 0.625)]));
        assert!(!cx.new_draw_event.will_redraw() && cx.passes[pass.draw_pass_id()].paint_dirty);
        assert_eq!(surface.spatial_reuse_count(), 1);
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
        let painter = surface.cache_test_state().0;
        assert_eq!((painter.plan_scratch.resets, painter.draw_layer.opacity), (before, 0.625));
        assert!(passes.iter().all(|&id| !cx.passes[id].paint_dirty));
    });
}

#[test]
fn scene_fades_patch_only_visible_recorded_draws() {
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let fonts = makepad_web_paint::ShaperCatalog::new(std::array::from_fn(|_| makepad_web_paint::FontFaceBytes::empty("sans-serif")),
            makepad_web_paint::FallbackOrder::BundledFirst);
        let mut view = crate::SceneView::new(1, wt::SurfaceId(1), fonts);
        view.retarget(1, 1);
        let window = wt::Rect::new(0., 0., 80., 60.);
        let value = |opacity| wt::EffectValue { opacity, ..Default::default() };
        let tree = wt::PropertyTree {
            transforms: vec![wt::TransformNode {
                key: wt::PropertyNodeKey(3), parent: None, op: wt::TransformOp::Matrix(wt::TransformValue::IDENTITY),
                flattens: false, backface_hidden: false,
            }],
            effects: [1, 2].map(|id| wt::EffectNode {
                key: wt::PropertyNodeKey(id), parent: None, transform: None, clip: None, value: value(0.25),
            }).into(),
            ..Default::default()
        };
        let block = |id, y| {
            let rect = wt::Rect::new(4., y, 20., 12.);
            Arc::new(wt::PaintBlock {
                block_id: wt::PaintBlockId(u64::from(id)), stacking_owner: wt::LayoutBoxId { slot: id, gen: 1 },
                property: wt::PropertyRef {
                    effect: Some(wt::PropertyNodeKey(id)), transform: (id == 2).then_some(wt::PropertyNodeKey(3)), clip: None,
                },
                local_bounds: rect, items: vec![DisplayItem::FillRect { rect, color: Color::WHITE, radii: BorderRadii::ZERO }],
                text: String::new(), fonts: Vec::new(), resource_gens: Vec::new(), subplan_3d: None,
            })
        };
        let scene = wt::Scene { viewport: Size::new(80., 60.), blocks: vec![block(1, 8.), block(2, 128.)].into(),
            property_tree: Arc::new(tree), ..Default::default() };
        let commit = |rev, delta| wt::SceneCommit {
            placement_id: 1, doc_incarnation: 1, nav_epoch: 1, surface_id: wt::SurfaceId(1), base_scene_rev: rev - 1,
            new_scene_rev: rev, resource_rev: 1, render_cycle: rev, ack_scroll_seq: 0, ack_wheel_seq: 0, scroll_epoch: 0, delta,
        };
        let scene = Arc::new(scene);
        view.commit(&commit(1, wt::SceneDelta::Full(scene.clone()))).unwrap();
        let selection = view.compositor().visibility.clone();
        surface.set_scene(&mut cx, &view, window);
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
        let before = surface.cache_test_state().0.plan_scratch.resets;
        cx.new_draw_event = DrawEvent::default();
        cx.passes[pass.draw_pass_id()].paint_dirty = false;
        let mut change = |cx: &mut Cx, surface: &mut WebSurface, rev, key, opacity| {
            view.commit(&commit(rev, wt::SceneDelta::PropertiesOnly {
                transform_updates: Vec::new(), clip_updates: Vec::new(), scroll_updates: Vec::new(), anim_tracks: None,
                effect_updates: vec![(wt::PropertyNodeKey(key), value(opacity))],
            })).unwrap();
            surface.set_scene(cx, &view, window);
        };
        change(&mut cx, &mut surface, 2, 2, 0.75);
        assert!(!cx.new_draw_event.will_redraw() && !cx.passes[pass.draw_pass_id()].paint_dirty);
        change(&mut cx, &mut surface, 3, 1, 0.5);
        assert!(!cx.new_draw_event.will_redraw() && cx.passes[pass.draw_pass_id()].paint_dirty);
        assert!(matches!(surface.display_list().unwrap().items[0], DisplayItem::PushOpacity(0.5)));
        assert_eq!(surface.cache_test_state().0.plan_scratch.resets, before);
        cx.draw_lists[draws.id()].recording_gen += 1;
        change(&mut cx, &mut surface, 4, 1, 0.6);
        assert!(cx.new_draw_event.draw_list_will_redraw(&cx, draws.id()));
        change(&mut cx, &mut surface, 5, 1, 0.);
        paint_surface(&mut cx, &mut surface, &pass, &mut draws, Some(1.));
        cx.new_draw_event = DrawEvent::default();
        cx.passes[pass.draw_pass_id()].paint_dirty = false;
        change(&mut cx, &mut surface, 6, 1, 0.8);
        assert!(cx.new_draw_event.will_redraw() || cx.passes[pass.draw_pass_id()].paint_dirty);
        assert!(view.compositor().visibility == selection);
        let check = |surface: &WebSurface, view: &crate::SceneView, rect, fills| {
            let list = surface.display_list().unwrap();
            assert_eq!(list.items.iter().filter(|i| matches!(i, DisplayItem::FillRect { .. })).count(), fills);
            assert_eq!(list.as_ref(), &view.flatten(rect));
        };
        check(&surface, &view, window, 1);
        for (rect, fills) in [(wt::Rect::new(0., 64., 80., 60.), 0), (wt::Rect::new(0., 124., 80., 60.), 1), (window, 1)] {
            surface.set_scene(&mut cx, &view, rect);
            check(&surface, &view, rect, fills);
        }

        // The same placement and blocks, in a replacement compositor whose
        // revision counter starts over. The second block now shows.
        let mut shifted = (*scene).clone();
        let mut to = wt::TransformValue::IDENTITY;
        to.matrix[13] = -120.;
        Arc::make_mut(&mut shifted.property_tree).transforms[0].op = wt::TransformOp::Matrix(to);
        view.release();
        view.retarget(1, 1);
        view.commit(&commit(1, wt::SceneDelta::Full(Arc::new(shifted)))).unwrap();
        assert!(view.compositor().visibility != selection);
        surface.set_scene(&mut cx, &view, window);
        check(&surface, &view, window, 2);

        // A geometry change followed by a fade before presentation still
        // requires a fresh selection, even though the last delta is a fade.
        for (rev, transform_updates, effect_updates) in [
            (2, vec![(wt::PropertyNodeKey(3), wt::TransformValue::IDENTITY)], vec![]),
            (3, vec![], vec![(wt::PropertyNodeKey(1), value(0.9))]),
        ] {
            view.commit(&commit(rev, wt::SceneDelta::PropertiesOnly {
                transform_updates, clip_updates: Vec::new(), scroll_updates: Vec::new(), anim_tracks: None, effect_updates,
            })).unwrap();
        }
        surface.set_scene(&mut cx, &view, window);
        check(&surface, &view, window, 1);
    });
}

#[test]
fn opacity_commit_validates_every_target_before_writing() {
    use DisplayItem::*;
    on_test_cx(|| {
        let mut cx = checkout_test_cx(register);
        let mut surface = cx.with_vm(WebSurface::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        pass.set_size(&mut cx, dvec2(80., 60.));
        let mut draws = DrawList2d::new(&mut cx);
        let rect = wt::Rect::new(4., 4., 48., 32.);
        let fill = FillRect { rect, color: Color::rgba(170, 45, 80, 190), radii: BorderRadii::ZERO };
        let canvas = CanvasHandle(1);
        let mut list = DisplayList::new(Size::new(80., 60.), Size::new(80., 100.), Color::WHITE);
        list.items.extend([
            PushScroll { id: wt::ScrollId(0), offset: Point::ZERO },
            PushOpacity(0.4), fill.clone(), PopOpacity,
            PushOpacity(0.7), DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(2.)]),
            fill.clone(), PushOpacity(0.2), DrawCanvas { canvas, rect }, PopOpacity,
            PushOpacity(0.6), fill.clone(), fill, PopOpacity, PopFilter, PopOpacity,
            PushOpacity(0.3), DrawImage { image: ImageHandle(99), rect }, PopOpacity,
            PushOpacity(0.4), DisplayItem::fill_gradient(rect, BorderRadii::ZERO, rect, Size::ZERO, wt::GradientFill {
                kind: wt::GradientKind::Linear { angle_deg: 90. }, repeating: false,
                stops: (0..5).map(|i| wt::GradientStop { offset: i as f32 * 0.25, color: Color::WHITE }).collect(),
            }), PopOpacity, PopScroll,
        ]);
        surface.compositor_mut().committed = Some(crate::CompositorFrame {
            structure_gen: 1, display_list: Arc::new(list.clone()), can_shift_scroll: true, ..Default::default()
        });
        surface.resources().put_rgba(&mut cx, canvas, 1, 1, &[45, 24, 189, 255]);
        surface.set_display_list_with_gen(&mut cx, Rc::new(list), 1, 1.);
        let paint = |cx: &mut Cx, surface: &mut WebSurface, draws: &mut DrawList2d| {
            paint_surface(cx, surface, &pass, draws, Some(1.));
            cx.new_draw_event = DrawEvent::default();
            cx.passes[pass.draw_pass_id()].paint_dirty = false;
        };
        let main = draws.id();
        let patch = |cx: &mut Cx, surface: &mut WebSurface, values: &[(usize, f32)]| {
            assert!(surface.patch_display_list_opacity(cx, 1, 1., values));
            cx.new_draw_event.draw_list_will_redraw(cx, main)
        };
        paint(&mut cx, &mut surface, &mut draws);
        let call = |surface: &mut WebSurface, slot| {
            let painter = surface.cache_test_state().0;
            painter.layers.opacity_call(painter.plan_scratch.opacity_op(slot).unwrap()).unwrap()
        };
        let direct = call(&mut surface, 1);
        let inst = *direct.area.valid_instance(&cx).unwrap();
        let colors = |cx: &Cx| {
            let item = &cx.draw_lists[inst.draw_list_id].draw_items[inst.draw_item_id];
            item.instances.as_ref().unwrap().to_vec()
        };
        let old = colors(&cx);
        assert!(!patch(&mut cx, &mut surface, &[(1, 0.4), (7, 0.2)]));
        assert!(!cx.passes[pass.draw_pass_id()].paint_dirty);
        let child = call(&mut surface, 7).area.draw_list_id().unwrap();
        cx.draw_lists[child].recording_gen += 1;
        assert!(patch(&mut cx, &mut surface, &[(1, 0.65), (7, 0.5)]));
        assert_eq!(colors(&cx), old, "a stale second target must leave the first untouched");
        assert!(matches!(surface.display_list().unwrap().items[1], PushOpacity(0.65)));
        paint(&mut cx, &mut surface, &mut draws);
        assert_ne!(colors(&cx), old);
        let nested = call(&mut surface, 10);
        assert!(!patch(&mut cx, &mut surface, &[(1, 0.8), (4, 0.35), (7, 0.6), (10, 0.45)]));
        paint(&mut cx, &mut surface, &mut draws);
        let reused = call(&mut surface, 10);
        assert_eq!((nested.area, nested.recording), (reused.area, reused.recording), "nested composite cache hit");
        let now = colors(&cx);
        assert!(patch(&mut cx, &mut surface, &[(1, 0.9), (16, 0.7)]));
        assert_eq!(colors(&cx), now, "missing image must not reuse the previous texture area");
        paint(&mut cx, &mut surface, &mut draws);
        assert!(patch(&mut cx, &mut surface, &[(19, 0.7)]), "five stops span two instances");
        paint(&mut cx, &mut surface, &mut draws);
        let now = colors(&cx);
        cx.redraw_list(call(&mut surface, 7).area.draw_list_id().unwrap());
        assert!(patch(&mut cx, &mut surface, &[(1, 0.2), (7, 0.9)]));
        assert_eq!(colors(&cx), now, "the pending draw takes the full commit");
        paint(&mut cx, &mut surface, &mut draws);
        // A no-op scene patch can skip drawing only on the current device,
        // with the exact picture and font generations of the last recording.
        let mut store = std::mem::take(surface.resources());
        let painter = surface.cache_test_state().0;
        assert!(painter.refresh_opacity(&mut cx, &store, &[]));
        let dpi = cx.passes[pass.draw_pass_id()].dpi_factor.replace(2.);
        assert!(!painter.refresh_opacity(&mut cx, &store, &[]));
        cx.passes[pass.draw_pass_id()].dpi_factor = dpi;
        painter.text_styles.font_gen ^= 1;
        assert!(!painter.refresh_opacity(&mut cx, &store, &[]));
        painter.text_styles.font_gen ^= 1;
        assert!(painter.refresh_opacity(&mut cx, &store, &[]));
        store.put_image_rgba(&mut cx, ImageHandle(99), 1, 1, &[10, 80, 90, 255]).unwrap();
        assert!(!painter.refresh_opacity(&mut cx, &store, &[]));
        *surface.resources() = store;
        paint(&mut cx, &mut surface, &mut draws);
        assert!(surface.shift_active_display_list(&mut cx, Point::new(0., 4.), 1.));
        cx.new_draw_event = DrawEvent::default();
        assert!(patch(&mut cx, &mut surface, &[(1, 0.7)]));
    });
}
