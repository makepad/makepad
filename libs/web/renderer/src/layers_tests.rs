use super::*;
use crate::image_store::WebResourceStore;
use crate::wt::{BackdropFilterData, DisplayItem, FillImageData, PushFilterData};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx};
use wt::DisplayItem::*;

struct PaintHarness {
    cx: makepad_widgets::test_cx::PooledCx,
    pass: DrawPass,
    draws: DrawList2d,
    event: DrawEvent,
    store: WebResourceStore,
    painter: DisplayListPainter,
    origin: Vec2d,
}

impl PaintHarness {
    fn new() -> Self {
        let mut cx = checkout_test_cx(|vm| { makepad_widgets::script_mod(vm); crate::script_mod(vm); });
        let painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let pass = DrawPass::new(&mut cx);
        let draws = DrawList2d::new(&mut cx);
        Self { cx, pass, draws, event: DrawEvent::default(), store: WebResourceStore::new(), painter, origin: dvec2(4., 8.) }
    }

    fn paint(&mut self, list: &wt::DisplayList, frames: usize) -> &DisplayListPainter {
        let size = dvec2(f64::from(list.viewport.width) * 2.0, f64::from(list.viewport.height) * 2.0);
        self.pass.set_size(&mut self.cx, size);
        for _ in 0..frames {
            let mut draw = CxDraw::new(&mut self.cx, &self.event);
            let mut drawing = Cx2d::new(&mut draw);
            drawing.begin_pass(&self.pass, Some(2.0));
            self.draws.begin_always(&mut drawing);
            drawing.begin_root_turtle(size, Layout::flow_down());
            self.painter.paint(&mut drawing, self.origin, list, &mut self.store);
            drawing.end_pass_sized_turtle();
            self.draws.end(&mut drawing);
            drawing.end_pass(&self.pass);
        }
        &self.painter
    }
}

fn layer_scene() -> wt::DisplayList {
    let fill = |x: f32| FillRect { rect: wt::Rect::new(x, 20.5, 30.0, 20.0), color: wt::Color::WHITE, radii: wt::BorderRadii::ZERO };
    let blur = DisplayItem::from(PushFilterData { bounds: wt::Rect::ZERO, ops: vec![wt::FilterOp::Blur(1.0)] });
    wt::DisplayList { viewport: wt::Size::new(200.0, 120.0), items: vec![
        PushOpacity(0.5), fill(10.0), blur, fill(20.0), PopFilter, PopOpacity], ..Default::default() }
}

#[test]
fn layers_nest_as_passes_and_their_shaders_compile_on_every_backend() {
    on_test_cx(|| {
        let mut harness = PaintHarness::new();
        harness.paint(&layer_scene(), 2);
        let PaintHarness { mut cx, pass, painter, .. } = harness;
        assert_eq!((painter.stats.layers, painter.stats.unsupported_effects), (2, 0));
        // In the order taken: the opacity layer, then the blur's two passes (last first) and its content.
        let slots = &painter.layers.slots;
        assert_eq!(slots.len(), 4, "the second paint took the targets of the first");
        let ids: Vec<_> = slots.iter().map(|s| s.target.pass.draw_pass_id()).collect();
        let parent = |id: DrawPassId| match cx.passes[id].parent { CxDrawPassParent::DrawPass(p) => Some(p), _ => None };
        assert_eq!(parent(ids[0]), Some(pass.draw_pass_id()), "the opacity layer is drawn for the page's pass");
        assert_eq!(parent(ids[1]), Some(ids[0]), "the last filter pass is drawn for the layer around it");
        assert_eq!((parent(ids[2]), parent(ids[3])), (Some(ids[1]), Some(ids[2])), "each pass is drawn for the one that reads it");
        assert_eq!(slots[0].target.size(), (88, 56), "ink in device pixels, grown to whole ones");
        assert_eq!(slots[3].target.size(), (76, 56), "the blurred ink and its reach of 4 pixels a side");
        assert_eq!([0, 1, 3].map(|i| slots[i].target.format()),
            [RenderTargetFormat::Bgra8, RenderTargetFormat::Rgba16f, RenderTargetFormat::Bgra8]);
        for (draw, word) in [(&painter.draw_layer.draw_vars, "opacity"), (&painter.draw_fx.draw_vars, "kernel")] {
            let id = draw.draw_shader_id.expect("layer shader");
            cx.with_vm(|vm| {
                let program = vm.cx().draw_shaders[id.index].mapping.source.as_object();
                for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                    let source = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                    let source = vm.heap().string_with(source, |_, s| s.to_string()).expect("shader source");
                    assert!(!source.starts_with("ERRORS:") && source.contains(word), "{backend}: {source}");
                }
            });
        }
    });
}

#[test]
fn layer_rect_snaps_to_device_pixels_and_coarse_cells() {
    let extent = wt::Rect::new(10.25, 3.0, 20.5, 9.0);
    let (rect, px) = layer_rect(extent, wt::Point::new(7.0, 76.0), 2.0, (1.0, 1.0));
    assert_eq!((rect.pos, rect.size, px), (dvec2(17.0, 79.0), dvec2(21.0, 9.0), (42, 18)));
    // Cells of 8 by 2 device pixels start at multiples of them, counted from the viewport.
    let (rect, px) = layer_rect(extent, wt::Point::new(7.0, 76.0), 2.0, (8.0, 2.0));
    assert_eq!((rect.pos, px), (dvec2(15.0, 79.0), (48, 18)));
    // Between device pixels the content keeps its fraction and the layer one more pixel.
    let (rect, px) = layer_rect(extent, wt::Point::new(7.25, 76.0), 2.0, (1.0, 1.0));
    assert_eq!((rect.pos, px), (dvec2(17.0, 79.0), (43, 18)));
    for unit in [(1.0, 1.0), (8.0, 2.0), (4096.0, 4096.0)] {
        let bound = snapped_px(extent, 2.0, unit);
        for origin in [wt::Point::ZERO, wt::Point::new(7.25, 76.0), wt::Point::new(-0.25, 0.125)] {
            let (_, px) = layer_rect(extent, origin, 2.0, unit);
            assert!(u64::from(px.0) <= bound.0 && u64::from(px.1) <= bound.1, "{px:?} exceeds {bound:?}");
        }
    }
}

#[test]
fn pool_texels_never_exceed_the_plan() {
    on_test_cx(|| {
        let slots_fit = |p: &DisplayListPainter| {
            let texels: u64 = p.layers.slots.iter().map(|s| {
                let (w, h) = s.target.size();
                u64::from(w) * u64::from(h)
            }).sum();
            assert!(texels <= p.stats.layer_texels, "{texels} allocated, {} funded", p.stats.layer_texels);
        };
        let mut harness = PaintHarness::new();
        slots_fit(harness.paint(&layer_scene(), 1));
        let rect = wt::Rect::new(0., 0., 10., 10.);
        let radii = wt::BorderRadii::ZERO;
        let fill = FillRect { rect, color: wt::Color::WHITE, radii };
        let list = wt::DisplayList { viewport: wt::Size::new(10., 10.), items: vec![
            PushOpacity(0.5), fill.clone(), DisplayItem::from(BackdropFilterData { rect, radii, ops: vec![wt::FilterOp::Blur(30000.)] }),
            fill, PopOpacity], ..Default::default() };
        // A newly painted surface exposes any allocation made for the folded group.
        harness.painter = harness.cx.with_vm(DisplayListPainter::script_new_with_default);
        let p = harness.paint(&list, 1);
        slots_fit(p);
        assert_eq!((p.stats.layer_fallbacks, p.stats.flattened_opacity), (1, 2));
        assert!(p.layers.slots.is_empty());
    });
}

fn repaint(h: &mut PaintHarness, list: &wt::DisplayList) -> usize {
    for slot in &h.painter.layers.slots { h.cx.passes[slot.target.pass.draw_pass_id()].paint_dirty = false; }
    h.paint(list, 1);
    let mut count = 0;
    for slot in &h.painter.layers.slots {
        let pass = slot.target.pass.draw_pass_id();
        if slot.used != h.painter.layers.paint { continue; }
        assert!(!h.cx.pass_attachment_is_stale(pass));
        count += usize::from(h.cx.passes[pass].paint_dirty);
    }
    count
}

#[test]
fn replacing_a_video_page_reuses_unchanged_mask_segments() {
    on_test_cx(|| {
        let mut h = PaintHarness::new();
        h.event.draw_lists.push(h.draws.id());
        let image = wt::ImageHandle(1);
        h.store.put_image_rgba(&mut h.cx, image, 1, 1, &[255; 4]).unwrap();
        let rect = wt::Rect::new(0., 0., 80., 45.);
        let fill = |rect, color| FillRect { rect, color, radii: wt::BorderRadii::ZERO };
        let mut list = wt::DisplayList { viewport: wt::Size::new(120., 96.), ..Default::default() };
        list.items.push(DrawVideo { video: wt::VideoHandle(1), rect });
        list.items.push(fill(rect, wt::Color::WHITE));
        for n in 0..33 {
            let at = wt::Rect::new((n % 11) as f32 * 10., 50. + (n / 11) as f32 * 10., 8., 8.);
            list.items.extend([PushMask { bounds: at }, fill(at, wt::Color::WHITE),
                MaskSource { luminance: false }, DisplayItem::DrawImage { rect: at, image }, PopMask]);
        }
        assert_eq!(repaint(&mut h, &list), 66);
        list.items[1] = fill(rect, wt::Color::BLACK);
        h.store.put_image_rgba(&mut h.cx, image, 1, 1, &[128; 4]).unwrap();
        assert_eq!(repaint(&mut h, &list), 33, "each resource-dependent mask still paints");
        let FillRect { color, .. } = &mut list.items[3] else { panic!() };
        *color = wt::Color::BLACK;
        assert_eq!(repaint(&mut h, &list), 1, "only the changed fill must redraw");
        list.items.insert(4, list.items[3].clone());
        assert_eq!(repaint(&mut h, &list), 1, "a second draw changes the segment");
        list.items.remove(4);
        assert_eq!(repaint(&mut h, &list), 1, "the multi-draw picture replaced the kept fill");
        assert_eq!(repaint(&mut h, &list), 0);
        h.event.redraw_all = true;
        assert_eq!(repaint(&mut h, &list), 66, "a forced redraw reaches the retained children");
        h.event.redraw_all = false;
        h.origin.x += 0.125;
        assert_eq!(repaint(&mut h, &list), 66, "subpixel placement changes coverage");
        h.painter.layers.release_all(&mut h.cx);
        assert_eq!(repaint(&mut h, &list), 66, "a released target has no retained picture");
    });
}

#[test]
fn mask_targets_track_gradient_stops_and_direct_svg_generation() {
    on_test_cx(|| {
        let mut h = PaintHarness::new();
        h.event.draw_lists.push(h.draws.id());
        let svg = wt::SvgHandle(1);
        let rect = wt::Rect::new(0., 0., 24., 24.);
        let gradient = wt::FillGradientData {
            rect, tile: rect, radii: wt::BorderRadii::ZERO, pitch: wt::Size::ZERO,
            fill: wt::GradientFill { kind: wt::GradientKind::Linear { angle_deg: 90. }, repeating: false,
                stops: vec![wt::GradientStop { offset: 0., color: wt::Color::WHITE },
                    wt::GradientStop { offset: 1., color: wt::Color::BLACK }] },
        };
        let image = FillImageData { rect, tile: rect, radii: wt::BorderRadii::ZERO, pitch: wt::Size::ZERO,
            picture: wt::PictureRef::Svg(svg) };
        let mut list = wt::DisplayList { viewport: wt::Size::new(64., 64.), items: vec![
            PushMask { bounds: rect }, FillGradient(Box::new(gradient)), MaskSource { luminance: false },
            DisplayItem::from(image), PopMask], ..Default::default() };
        let square = "<svg width='24' height='24'><rect width='24' height='24'/></svg>";
        h.store.put_svg(svg, square).unwrap();
        assert_eq!(repaint(&mut h, &list), 2);
        assert_eq!(repaint(&mut h, &list.clone()), 0);
        let FillGradient(g) = &mut list.items[1] else { panic!() };
        g.fill.stops[0].offset = 0.5;
        assert_eq!(repaint(&mut h, &list), 1, "only the changed gradient");
        h.store.put_svg(svg, "<svg width='24' height='24'><circle r='6'/></svg>").unwrap();
        assert_eq!(repaint(&mut h, &list), 1, "new art behind the same handle");
        let FillImage(f) = &mut list.items[3] else { panic!() };
        f.tile.x += 1.;
        assert_eq!(repaint(&mut h, &list), 1, "tile placement affects coverage");
        assert_eq!(repaint(&mut h, &list), 0);
        h.store.remove_svg(svg);
        assert_eq!(repaint(&mut h, &list), 1);
        assert_eq!(h.painter.missing_resources, 1);
        h.store.put_svg(svg, square).unwrap();
        assert_eq!(repaint(&mut h, &list), 1);
        let FillImage(f) = &mut list.items[3] else { panic!() };
        f.pitch.width = 24.;
        assert_eq!(repaint(&mut h, &list), 2);
        let debit = h.painter.stats.texels_left;
        assert_eq!(repaint(&mut h, &list), 0, "the SVG tile and mask are kept together");
        assert_eq!(h.painter.stats.texels_left, debit, "reuse preserves the budget for later SVGs");
    });
}

#[test]
fn mask_and_blend_targets_follow_their_passes() {
    on_test_cx(|| {
        let mut h = PaintHarness::new();
        let r = wt::Rect::new(1.5, 2., 4., 3.);
        let radii = wt::BorderRadii::ZERO;
        let fill = FillRect { rect: r, color: wt::Color::WHITE, radii };
        let group = PushGroup { blend: wt::BlendMode::ColorBurn, isolate: false };
        let mut list = wt::DisplayList { viewport: wt::Size::new(20., 15.), ..Default::default() };
        let sizes = |p: &DisplayListPainter| p.layers.slots.iter().map(|s| s.target.size()).collect::<Vec<_>>();
        for luminance in [false, true] {
            h.origin = dvec2(4.125, 8.125);
            let bounds = wt::Rect::new(1.125, 2.125, 3.625, 2.625);
            list.items = vec![PushMask { bounds }, fill.clone(), MaskSource { luminance }, fill.clone(), PopMask];
            let p = h.paint(&list, 1);
            assert_eq!(sizes(p), [(8, 6); 2], "both targets span the exact outward-snapped mask bounds");
            assert_eq!(p.draw_layer.aux_mode, if luminance { 4.0 } else { 3.0 });
            for slot in &h.painter.layers.slots {
                assert!(matches!(h.cx.passes[slot.target.pass.draw_pass_id()].parent,
                    CxDrawPassParent::DrawPass(id) if id == h.pass.draw_pass_id()), "both textures are children of the composite");
            }
        }

        h.origin = dvec2(4., 8.);
        h.painter = h.cx.with_vm(DisplayListPainter::script_new_with_default);
        list.items = vec![fill.clone(), group.clone(), fill.clone(), PopGroup];
        let p = h.paint(&list, 2);
        assert_eq!(sizes(p), [(40, 30), (0, 0), (8, 6), (8, 6)],
            "one root texture for both segments, then the copy under the group and the group's ink");
        assert_eq!(p.draw_blend.mode, wt::BlendMode::ColorBurn as u8 as f32);
        assert_eq!(p.draw_blend.backdrop_pos, vec2(1.5, 2.), "the copy starts where the group's layer does, in the root layer");
        let slots = &h.painter.layers.slots;
        let pass = |i: usize| &h.cx.passes[slots[i].target.pass.draw_pass_id()];
        let parent = |i: usize| match pass(i).parent { CxDrawPassParent::DrawPass(id) => Some(id), _ => None };
        let id = |i: usize| Some(slots[i].target.pass.draw_pass_id());
        assert_eq!(parent(1), Some(h.pass.draw_pass_id()), "the second root segment is what the page composites");
        assert_eq!((parent(2), parent(0)), (id(1), id(2)), "the copy reads the first segment and is read by the second");
        assert_eq!(parent(3), id(1), "the group is blended into the second segment");
        // The second segment keeps the first one's picture in the same texture, so the passes
        // under it paint again whenever it does.
        let attached = |i: usize| &pass(i).color_textures[0];
        assert!(attached(1).texture == slots[0].target.texture && attached(0).texture == slots[0].target.texture);
        assert!(matches!(attached(1).clear_color, DrawPassClearColor::InitWith(_)) && matches!(attached(0).clear_color, DrawPassClearColor::ClearWith(_)));
        assert_eq!([0, 1, 2, 3].map(|i| pass(i).live_with_parent), [true, false, true, false]);
        h.painter.layers.release_all(&mut h.cx);
        assert!(h.painter.layers.slots.iter().all(|s| s.shared.is_none() && h.cx.passes[s.target.pass.draw_pass_id()].color_textures.is_empty()),
            "a released pool names no texture, a shared one included");

        h.painter = h.cx.with_vm(DisplayListPainter::script_new_with_default);
        let tint = DisplayItem::from(BackdropFilterData { rect: r, radii, ops: vec![wt::FilterOp::ColorMatrix([0.; 20])] });
        list.items = vec![PushMask { bounds: r }, fill.clone(), tint.clone(), group.clone(), fill.clone(), PopGroup,
            MaskSource { luminance: true }, tint, group, fill, PopGroup, PopMask];
        let p = h.paint(&list, 2);
        let (seg, shared) = ((8, 6), (0, 0));
        assert_eq!(sizes(p), [seg, seg, shared, seg, seg, seg, shared, seg, seg],
            "content: two textures for three segments, a copy and a group; source: one texture for two segments, a copy and a group");
        assert_eq!((p.stats.layer_passes, p.draw_layer.aux_mode), (9, 4.0));
    });
}

#[test]
fn release_all_empties_and_repaint_reuses() {
    on_test_cx(|| {
        let mut harness = PaintHarness::new();
        let list = layer_scene();
        let sizes = |p: &DisplayListPainter| p.layers.slots.iter().map(|s| s.target.size()).collect::<Vec<_>>();
        let before = sizes(harness.paint(&list, 1));
        harness.painter.layers.release_all(&mut harness.cx);
        assert_eq!(sizes(&harness.painter), [(0, 0); 4]);
        assert_eq!(sizes(harness.paint(&list, 1)), before, "the four released slots are resized in place");

        let rect = wt::Rect::new(0., 0., 2., 3.);
        let fill = FillRect { rect, radii: wt::BorderRadii::ZERO, color: wt::Color::WHITE };
        let other = wt::DisplayList { items: vec![PushOpacity(0.5), fill.clone(), fill, PopOpacity],
            viewport: list.viewport, ..Default::default() };
        let with_new_size = sizes(harness.paint(&other, 1));
        assert_eq!(&with_new_size[..4], before.as_slice(), "live targets keep their size");
        assert_eq!(with_new_size[4..], [(4, 6)]);
        assert_eq!(sizes(harness.paint(&list, 3)), with_new_size, "idle pictures stay while the budget fits");
        let budget = crate::PaintStats { layer_texels: harness.painter.layers.slots[..4].iter().map(|s| {
            let (w, h) = s.target.size();
            u64::from(w) * u64::from(h)
        }).sum(), ..Default::default() };
        harness.painter.layers.trim(&mut harness.cx, &budget);
        assert_eq!(sizes(harness.paint(&list, 1)), before, "the idle trailing slot was trimmed");
    });
}

#[test]
fn svg_tiles_debit_the_budget() {
    on_test_cx(|| {
        let mut harness = PaintHarness::new();
        let svg = wt::SvgHandle(1);
        harness.store.put_svg(svg, "<svg width='2' height='2'><rect width='2' height='2'/></svg>").unwrap();
        let image = |w, h| DisplayItem::from(FillImageData { rect: wt::Rect::new(0., 0., 1., 1.), tile: wt::Rect::new(0., 0., w, h),
            radii: wt::BorderRadii::all(0.25), pitch: wt::Size::new(w, h), picture: wt::PictureRef::Svg(svg) });
        let mut list = wt::DisplayList { viewport: wt::Size::new(1., 1.), items: vec![image(2., 2.), image(2., 2.)],
            ..Default::default() };
        let p = harness.paint(&list, 1);
        assert_eq!((p.stats.texels_left, p.stats.passes_left), (64 - 16, 256 - 1), "one charge for a shared 4×4 tile");
        assert_eq!(p.layers.slots.len(), 1);

        list.items.extend([image(96., 0.5), image(96., 0.5), image(3., 3.)]);
        let p = harness.paint(&list, 1);
        assert_eq!((p.stats.texels_left, p.stats.passes_left), (0, 254));
        assert_eq!(p.layers.slots.len(), 2, "the last tile drew directly with zero budget");
        assert_eq!(p.layers.slots[1].target.size(), (48, 1), "the long tile fits the remaining texels");
        assert_eq!(p.draw_image.src_size, vec2(48., 1.), "the tiled draw samples its reduced texture");
        let items = &harness.cx.draw_lists[harness.draws.draw_list_id()].draw_items;
        let direct = items[items.len() - 1].kind.draw_call().expect("direct SVG in the page pass");
        let uniforms = &harness.cx.draw_shaders[direct.draw_shader_id.index].mapping.dyn_uniforms;
        for (id, expected) in [(live_id!(bg_rect), [0., 0., 1., 1.]), (live_id!(bg_radii), [0.25; 4])] {
            let at = uniforms.find(id).expect("SVG background clip uniform").offset;
            assert_eq!(direct.dyn_uniforms[at..at + 4], expected, "the direct tile is clipped to its rounded background");
        }
        let view = uniforms.find(live_id!(view_size)).expect("SVG viewport clip uniform").offset;
        let background = uniforms.find(live_id!(bg_rect)).expect("SVG background clip uniform").offset;
        assert_eq!(direct.dyn_uniforms[view..view + 2], [3., 3.], "the direct tile is clipped to its own viewport");

        // An image whose paths leave its viewBox (a slanted edge cut off by the image's side)
        // draws inside its box only: the viewport clip is the box in the sample plane.
        harness.store.put_svg(svg, "<svg viewBox='0 0 4 2'><path d='M0,0L6,3L-2,3Z'/></svg>").unwrap();
        let list = wt::DisplayList { viewport: wt::Size::new(64., 64.),
            items: vec![wt::DisplayItem::DrawSvg { rect: wt::Rect::new(10., 20., 59.35, 34.), svg }], ..Default::default() };
        harness.paint(&list, 1);
        let items = &harness.cx.draw_lists[harness.draws.draw_list_id()].draw_items;
        let image = items[items.len() - 1].kind.draw_call().expect("the image SVG in the page pass");
        // The right edge, 69.35, is on the nearest device pixel (two to a unit): 69.5.
        assert_eq!(image.dyn_uniforms[view..view + 2], [59.5, 34.], "an image SVG is clipped to its box");
        assert_eq!(image.dyn_uniforms[background + 2..background + 4], [0.; 2], "an image SVG has no background clip");
    });
}

#[test]
fn shape_mask_handles_empty_coverage_at_device_edges() {
    let shape = wt::ClipShape::Ellipse { center: wt::Point::ZERO, radii: wt::Size::new(2., 2.) };
    for first in [(i32::MAX, 0), (0, i32::MAX), (i32::MIN, 0)] {
        assert_eq!(shape_mask(&shape, Affine::IDENTITY, first, (2, 2), 1.), [0; 4]);
    }
}

#[test]
fn backdrop_host_uses_root_crop_registers_reader_and_fits_budget() {
    on_test_cx(|| {
        let mut h = PaintHarness::new();
        let bg = FillRect { rect: wt::Rect::new(0., 0., 60., 60.), color: wt::Color::rgb(220, 40, 40), radii: wt::BorderRadii::ZERO };
        let r = wt::Rect::new(15., 15., 20., 20.);
        let fg = FillRect { rect: r, color: wt::Color::rgba(255, 255, 255, 80), radii: wt::BorderRadii::ZERO };
        let host = PushGroup { blend: wt::BlendMode::Normal, isolate: false };
        let blur = DisplayItem::from(BackdropFilterData { rect: r, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::Blur(2.0)] });
        let tint = DisplayItem::from(BackdropFilterData { rect: r, radii: wt::BorderRadii::ZERO, ops: vec![wt::FilterOp::ColorMatrix([0.5; 20])] });
        let ellipse = wt::ClipShape::Ellipse { center: wt::Point::new(25., 25.), radii: wt::Size::new(10., 10.) };

        let cases = [
            ("opacity_blur", vec![bg.clone(), host.clone(), PushOpacity(0.5), blur.clone(), fg.clone(), PopOpacity, PopGroup]),
            ("folded_opacity_clip_blur", vec![bg.clone(), host.clone(), PushOpacity(0.5), PushClipShape(Box::new(ellipse)), blur.clone(), fg.clone(), PopClip, PopOpacity, PopGroup]),
            ("blend_and_blur", vec![bg.clone(), host.clone(), PushGroup { blend: wt::BlendMode::Multiply, isolate: false }, blur, fg.clone(), PopGroup, PopGroup]),
            ("isolate_matrix_and_nested", vec![bg, host, PushGroup { blend: wt::BlendMode::Normal, isolate: true }, tint.clone(), fg, tint, PopGroup, PopGroup]),
        ];
        for (name, items) in cases {
            h.painter = h.cx.with_vm(DisplayListPainter::script_new_with_default);
            let list = wt::DisplayList { viewport: wt::Size::new(60., 60.), items, ..Default::default() };
            let p = h.paint(&list, 2);
            assert_eq!((p.stats.layers, p.stats.layer_fallbacks), (2, 0), "{name}");
            let allocated: u64 = p.layers.slots.iter().map(|s| {
                let (w, h) = s.target.size();
                u64::from(w) * u64::from(h)
            }).sum();
            assert!(allocated <= p.stats.layer_texels, "{name}: {allocated} allocated > {} funded", p.stats.layer_texels);
            assert!(p.layers.slots.iter().any(|s| s.shared.is_some()), "{name}: host surface uses shared-texture split");
        }
    });
}

#[test]
fn filter_reuse_tracks_canvas_generation_inner_alpha_and_child_redraws() {
    on_test_cx(|| {
        let mut h = PaintHarness::new();
        let rect = wt::Rect::new(10., 10., 60., 40.);
        let canvas = wt::CanvasHandle(7);
        h.store.put_rgba(&mut h.cx, canvas, 1, 1, &[200; 4]);
        let draw = DrawCanvas { canvas, rect };
        let mut list = wt::DisplayList { viewport: wt::Size::new(100., 80.), items: vec![
            PushOpacity(0.3), DisplayItem::push_filter(rect, vec![wt::FilterOp::Blur(2.)]),
            draw.clone(), PushOpacity(0.4), draw, PopOpacity, PopFilter, PopOpacity,
        ], ..Default::default() };
        let passes = repaint(&mut h, &list);
        assert!(passes >= 3);
        list.items[0] = PushOpacity(0.6);
        assert_eq!(repaint(&mut h, &list), 0);
        assert_eq!(h.painter.draw_layer.opacity, 0.6);
        list.items[3] = PushOpacity(0.7);
        assert_eq!(repaint(&mut h, &list), passes, "the other canvas is below the crossfade");
        h.store.put_rgba(&mut h.cx, canvas, 1, 1, &[0; 4]);
        assert_eq!(repaint(&mut h, &list), passes);
        assert_eq!(repaint(&mut h, &list), 0);
        h.event.draw_lists.push(h.painter.layers.slots.last().unwrap().target.list.id());
        assert_eq!(repaint(&mut h, &list), passes);
        h.event.draw_lists.clear();
        h.cx.record_list_when_reached(h.painter.layers.slots.last().unwrap().target.list.id());
        assert_eq!(repaint(&mut h, &list), passes, "the pass was marked outside the draw event");
        assert_eq!(repaint(&mut h, &list), 0);
        h.store.remove_canvas(canvas);
        assert_eq!(repaint(&mut h, &list), passes);
        assert_eq!(h.painter.missing_resources, 2);
        let image = wt::ImageHandle(7);
        list.items[2] = DisplayItem::DrawImage { image, rect };
        list.items[4] = FillRect { rect, color: wt::Color::BLACK, radii: wt::BorderRadii::ZERO };
        for color in [0, 255] {
            h.store.put_image_rgba(&mut h.cx, image, 1, 1, &[color; 4]).unwrap();
            assert_eq!(repaint(&mut h, &list), passes);
            assert_eq!(repaint(&mut h, &list), 0);
        }
        h.store.remove_image(image);
        assert_eq!(repaint(&mut h, &list), passes);
        assert_eq!(h.painter.missing_resources, 1);
        for item in [DrawVideo { rect, video: wt::VideoHandle(1) },
            EmbedSurface { rect, surface_id: wt::SurfaceId(1), clip_radii: wt::BorderRadii::ZERO }] {
            list.items[2] = item;
            assert_eq!(repaint(&mut h, &list), passes);
            assert_eq!(repaint(&mut h, &list), passes, "live pictures are resolved on every draw");
        }
    });
}

#[test]
fn isolated_blend_retains_its_crop_but_a_root_backdrop_always_paints() {
    on_test_cx(|| {
        let mut h = PaintHarness::new();
        let rect = wt::Rect::new(1., 1., 30., 20.);
        let radii = wt::BorderRadii::ZERO;
        let fill = FillRect { rect, color: wt::Color::WHITE, radii };
        let mut list = wt::DisplayList { viewport: wt::Size::new(100., 80.), items: vec![
            PushMask { bounds: rect }, PushGroup { blend: wt::BlendMode::Normal, isolate: true },
            fill.clone(), PushGroup { blend: wt::BlendMode::Exclusion, isolate: false }, fill.clone(),
            PopGroup, PopGroup, MaskSource { luminance: false }, fill.clone(), PopMask,
        ], ..Default::default() };
        assert_eq!(repaint(&mut h, &list), 6);
        assert_eq!(repaint(&mut h, &list), 0);
        list.items[2] = FillRect { rect, color: wt::Color::BLACK, radii };
        assert_eq!(repaint(&mut h, &list), 5, "a new owner changes the blend, not the mask source");
        list.items = vec![fill, DisplayItem::from(BackdropFilterData {
            rect, radii, ops: vec![wt::FilterOp::Blur(2.)],
        })];
        let passes = repaint(&mut h, &list);
        assert!(passes > 1);
        assert_eq!(repaint(&mut h, &list), passes);
    });
}
