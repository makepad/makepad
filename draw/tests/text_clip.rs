//! PNG regression for retained text and quad clipping on the native HAL GPU backend.
//! Run with MAKEPAD_HAL_BACKEND=offscreen on a native GPU.
//! MAKEPAD_TEST_OUT_DIR optionally retains the compared PNGs.
#![cfg(not(target_arch = "wasm32"))]

use makepad_draw::makepad_script::{
    shader_backend::ShaderBackend,
    shader_ir_draw::{compile_draw_shader_ir_with, IrCompileOptions},
};
use makepad_draw::text::{
    geom::Point,
    rasterizer::{AtlasKind, OutlineRasterizationMode},
};
use makepad_draw::*;
use std::{cell::{Cell, RefCell}, path::Path, rc::Rc};

const WIDTH: usize = 320;
const HEIGHT: usize = 240;
const CLIP: [usize; 4] = [96, 72, 224, 168];

#[derive(Clone, Copy, Debug)]
enum GlyphPath {
    Coverage,
    Sdf,
    Slug,
    Emoji,
}

#[derive(Clone, Copy)]
struct Scene {
    glyph_path: GlyphPath,
    translation: Vec2d,
    shift: Vec2d,
    text_offset: Vec2d,
    list_clip: Option<[usize; 4]>,
    instance_clip: bool,
}

fn render(scene: Scene, directory: &Path) -> Vec<u8> {
    std::fs::create_dir_all(directory).unwrap();
    let mut state = None;
    let glyphs_ready = Rc::new(Cell::new(false));
    let draw_glyphs_ready = glyphs_ready.clone();
    let cx = Rc::new(RefCell::new(Cx::new(Box::new(move |cx, event| {
        if matches!(event, Event::Startup) {
            let (text, quad) = cx.with_vm(|vm| {
                makepad_platform::script::script_mod(vm);
                makepad_draw::script_mod(vm);
                let font = if matches!(scene.glyph_path, GlyphPath::Emoji) {
                    "self:../widgets/resources/NotoColorEmoji.ttf"
                } else {
                    "self:../widgets/resources/IBMPlexSans-Text.ttf"
                };
                let source = script! {
                    use mod.draw.*
                    use mod.text.*
                    use mod.res.*
                    DrawText{
                        color: #fff
                        text_style: TextStyle{
                            font_size: 48
                            font_family: FontFamily{
                                regular := FontMember{res: crate_resource(#(font))}
                            }
                        }
                    }
                };
                let value = vm.eval(source);
                if scene.list_clip.is_none() && scene.translation == dvec2(0.0, 0.0) {
                    let io_self = value.as_object().unwrap();
                    for backend in [
                        ShaderBackend::Metal,
                        ShaderBackend::Glsl,
                        ShaderBackend::Hlsl,
                        ShaderBackend::Wgsl,
                        ShaderBackend::Rust,
                    ] {
                        let opts = IrCompileOptions { backend, ..Default::default() };
                        let output = compile_draw_shader_ir_with(vm, io_self, &opts);
                        assert!(
                            !output.has_errors,
                            "text shader compilation failed for {backend:?}"
                        );
                    }
                    println!(
                        "{:?} text vertex backends: Metal GL/WebGL D3D11 WGSL Rust OK",
                        scene.glyph_path
                    );
                }
                let text = DrawText::script_from_value(vm, value);
                let mut quad = DrawColor::script_new_with_default(vm);
                quad.color = vec4(1.0, 0.0, 0.0, 1.0);
                (text, quad)
            });
            let mut window = WindowHandle::new(cx);
            window.configure_window(
                cx,
                dvec2(WIDTH as f64, HEIGHT as f64),
                dvec2(0.0, 0.0),
                false,
                "Text clip regression".into(),
            );
            let pass = DrawPass::new(cx);
            window.set_pass(cx, &pass);
            pass.set_window_clear_color(cx, vec4(0.0, 0.0, 0.0, 1.0));
            state = Some((
                window,
                pass,
                DrawList2d::new(cx),
                DrawList2d::new(cx),
                text,
                quad,
            ));
            cx.redraw_all();
        }
        if let Event::Draw(event) = event {
            draw_glyphs_ready.set(true);
            let (_, pass, root, list, text, quad) = state.as_mut().unwrap();
            let mut draw = CxDraw::new(cx, event);
            let mut cx = Cx2d::new(&mut draw);
            cx.begin_pass(pass, None);
            root.begin_always(&mut cx);
            cx.begin_root_turtle(dvec2(WIDTH as f64, HEIGHT as f64), Layout::flow_overlay());
            list.begin_always(&mut cx);
            if scene.instance_clip {
                cx.push_clip_rect(Rect {
                    pos: dvec2(90.0, 50.0),
                    size: dvec2(110.0, 100.0),
                });
            }
            quad.draw_abs(
                &mut cx,
                Rect {
                    pos: dvec2(12.0, 12.0),
                    size: dvec2(296.0, 216.0),
                },
            );
            let run = if matches!(scene.glyph_path, GlyphPath::Emoji) {
                "😀😀😀😀😀"
            } else if matches!(scene.glyph_path, GlyphPath::Coverage) {
                text.text_style.font_size = 15.0;
                "T HEITHEITHEI"
            } else {
                "HHHHHHHH"
            };
            cx.fonts.borrow_mut().set_outline_rasterization_mode(OutlineRasterizationMode::Sdf);
            for y in [40.0, 120.0] {
                if matches!(scene.glyph_path, GlyphPath::Coverage) {
                    let x = if y == 40.0 { 24.0 } else { 24.5 };
                    text.draw_abs(&mut cx, dvec2(x, y) + scene.text_offset, run);
                    if text.texture_index == -1.0 {
                        draw_glyphs_ready.set(false);
                    } else {
                        assert_eq!(text.texture_index, -3.0, "must exercise both coverage phases");
                    }
                } else if matches!(scene.glyph_path, GlyphPath::Slug) {
                    text.draw_abs(&mut cx, dvec2(24.0, y), run);
                    assert_eq!(text.texture_index, 3.0, "must exercise vector glyphs");
                } else {
                    // Explicit raster API also exercises SDF/MSDF on hosts that
                    // normally choose vector outlines at every font size.
                    let layout = text.layout(&mut cx, 0.0, 0.0, None, false, Align::default(), run);
                    let mut glyphs = Vec::new();
                    for row in &layout.rows {
                        for glyph in &row.glyphs {
                            let request_size = glyph.font_size_in_lpxs;
                            let raster = glyph.rasterize(request_size).unwrap();
                            let expected = match scene.glyph_path {
                                GlyphPath::Sdf => AtlasKind::Grayscale,
                                GlyphPath::Emoji => AtlasKind::Color,
                                GlyphPath::Slug | GlyphPath::Coverage => unreachable!(),
                            };
                            if raster.atlas_kind != expected {
                                // HAL rasterisation is asynchronous. Capture only the requested kind.
                                assert!(raster.atlas_kind == AtlasKind::Unresolved);
                                draw_glyphs_ready.set(false);
                            }
                            glyphs.push((
                                Point::new(
                                    24.0 + row.origin_in_lpxs.x + glyph.origin_in_lpxs.x,
                                    y as f32 + row.origin_in_lpxs.y + glyph.origin_in_lpxs.y,
                                ),
                                glyph.font_size_in_lpxs,
                                raster,
                            ));
                        }
                    }
                    text.draw_rasterized_glyphs_abs(&mut cx, &glyphs, vec4(1.0, 1.0, 1.0, 1.0));
                }
            }
            if scene.instance_clip {
                cx.pop_clip_rect();
            }
            list.end(&mut cx);
            cx.end_pass_sized_turtle();
            root.end(&mut cx);
            cx.end_pass(pass);

            // Retain the emitted instances: only list uniforms change. Quads
            // expect view_clip in list space, so inverse-translate the desired
            // screen rectangle, just as Atlas does for its retained scene.
            let mut transform = Mat4f::identity();
            transform.v[12] = scene.translation.x as f32;
            transform.v[13] = scene.translation.y as f32;
            let uniforms = &mut cx.draw_lists[list.id()].draw_list_uniforms;
            uniforms.view_shift = scene.shift.into();
            if let Some([left, top, right, bottom]) = scene.list_clip {
                uniforms.view_clip = vec4(
                    left as f32 - scene.translation.x as f32,
                    top as f32 - scene.translation.y as f32,
                    right as f32 - scene.translation.x as f32,
                    bottom as f32 - scene.translation.y as f32,
                );
            }
            list.set_view_transform(&mut cx, &transform);
        }
    }))));
    cx.borrow_mut().init_cx_os();
    capture(&cx, &directory.join("window_0_frame_000000.png"), &glyphs_ready);
    let bytes = std::fs::read(directory.join("window_0_frame_000000.png")).unwrap();
    let mut png = makepad_zune_png::PngDecoder::new(
        makepad_zune_png::makepad_zune_core::bytestream::ZCursor::new(bytes),
    );
    let pixels = png.decode_raw().unwrap();
    assert_eq!(png.dimensions().unwrap(), (WIDTH, HEIGHT));
    assert_eq!(pixels.len(), WIDTH * HEIGHT * 4);
    pixels
}

fn diff(a: &[u8], b: &[u8]) -> usize {
    a.chunks_exact(4)
        .zip(b.chunks_exact(4))
        .filter(|(a, b)| a != b)
        .count()
}

#[test]
fn text_clips_like_quads_after_view_transform() {
    let keep = std::env::var_os("MAKEPAD_TEST_OUT_DIR");
    let directory = keep
        .as_ref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("makepad-text-clip-{}", std::process::id()))
        });
    for glyph_path in [
        GlyphPath::Coverage,
        GlyphPath::Sdf,
        GlyphPath::Slug,
        GlyphPath::Emoji,
    ] {
        let name = format!("{glyph_path:?}");
        let base = Scene {
            glyph_path,
            translation: dvec2(0.0, 0.0),
            shift: dvec2(0.0, 0.0),
            text_offset: dvec2(0.0, 0.0),
            list_clip: None,
            instance_clip: false,
        };
        let baseline = render(base, &directory.join(format!("{name}_baseline")));
        if matches!(glyph_path, GlyphPath::Coverage) {
            // The second T is half a pixel to the right. It must have its
            // own coverage, even after undoing either whole-pixel translation.
            let ink = |x: usize, y: usize| baseline[(y * WIDTH + x) * 4 + 1];
            for dx in [0, 1] {
                assert!((40..80).any(|y| (22..36).any(|x| {
                    ink(x, y).abs_diff(ink(x + dx, y + 80)) > 8
                })));
            }
            // Same final pen, reached through fractional layout, scrolling and translation.
            let shifted = render(
                Scene {
                    text_offset: dvec2(-0.375, 0.375),
                    translation: dvec2(0.25, -0.25),
                    shift: dvec2(0.125, -0.125),
                    ..base
                },
                &directory.join("Coverage_fractional"),
            );
            // Green is just the white ink over the red quad.
            assert!(baseline.chunks_exact(4).zip(shifted.chunks_exact(4))
                .all(|(a, b)| a[1].abs_diff(b[1]) <= 1));
        }
        let control = render(
            Scene {
                list_clip: Some([0, 0, WIDTH, HEIGHT]),
                ..base
            },
            &directory.join(format!("{name}_control")),
        );
        let changed = diff(&baseline, &control);
        println!(
            "{name} identity pixel diff: {changed}/{} ({:.6}%)",
            WIDTH * HEIGHT,
            changed as f64 * 100.0 / (WIDTH * HEIGHT) as f64
        );
        assert!(changed as f64 / (WIDTH * HEIGHT) as f64 <= 0.005);

        for (case, shift, instance_clip) in [
            ("translated", dvec2(0.0, 0.0), false),
            ("shifted_intersection", dvec2(11.0, -9.0), true),
        ] {
            let scene = Scene {
                translation: dvec2(25.0, 17.0),
                shift,
                instance_clip,
                ..base
            };
            let reference = render(scene, &directory.join(format!("{name}_{case}_reference")));
            let clipped = render(
                Scene {
                    list_clip: Some(CLIP),
                    ..scene
                },
                &directory.join(format!("{name}_{case}_clipped")),
            );
            let [left, top, right, bottom] = CLIP;
            let mut expected = reference.clone();
            let mut outside_ink = 0;
            let mut outside_pixels = 0;
            let mut inside_ink = 0;
            let mut removed_ink = 0;
            let mut quad_boundary = 0;
            for y in 0..HEIGHT {
                for x in 0..WIDTH {
                    let offset = (y * WIDTH + x) * 4;
                    let pixel = &clipped[offset..offset + 4];
                    let original = &reference[offset..offset + 4];
                    let ink = pixel[1] > 8 || pixel[2] > 8;
                    if x < left || x >= right || y < top || y >= bottom {
                        outside_ink += usize::from(pixel[1] != 0 || pixel[2] != 0);
                        outside_pixels += usize::from(pixel[..3] != [0, 0, 0]);
                        removed_ink += usize::from(original[1] > 8 || original[2] > 8);
                        expected[offset..offset + 4].copy_from_slice(&[0, 0, 0, 255]);
                    } else {
                        inside_ink += usize::from(ink);
                        if (x == left || x == right - 1) && pixel == [255, 0, 0, 255] {
                            quad_boundary += 1;
                        }
                    }
                }
            }
            let changed = diff(&expected, &clipped);
            println!("{name} {case} pixels: outside_glyph={outside_ink} outside_clip={outside_pixels} inside_glyph={inside_ink} removed_glyph={removed_ink} quad_boundary={quad_boundary} crop_diff={changed}/{}", WIDTH * HEIGHT);
            assert_eq!(
                outside_ink, 0,
                "{name} {case}: glyph leaked outside list clip"
            );
            assert_eq!(
                outside_pixels, 0,
                "{name} {case}: pixels leaked outside list clip"
            );
            assert!(
                inside_ink > 100 && removed_ink > 100,
                "must visibly cut glyphs"
            );
            assert!(quad_boundary > 10, "quad must reach the same clip boundary");
            assert!(
                changed as f64 / (WIDTH * HEIGHT) as f64 <= 0.005,
                "{name} {case}: clipping changed glyph sampling"
            );
        }
    }
    if keep.is_none() {
        std::fs::remove_dir_all(directory).unwrap();
    }
}

fn capture(cx: &Rc<RefCell<Cx>>, path: &Path, glyphs_ready: &Cell<bool>) {
    use makepad_draw::makepad_platform::makepad_hal::{self as hal_api, Hal, OpenReq, open_flags};
    let hal = Hal::global();
    let mut req = OpenReq::from_env(0, open_flags::OFFSCREEN_WINDOWS, 1.0);
    req.flags |= open_flags::OFFSCREEN_WINDOWS | open_flags::RETAIN_WINDOWS;
    let info = hal.open(&req);
    assert_ne!(info.backend, hal_api::backend_id::HEADLESS, "pixel comparisons require a GPU");
    cx.borrow_mut().hal_attach_session(info);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let pixels = loop {
        assert!(std::time::Instant::now() < deadline, "HAL capture timed out waiting for the requested glyph kinds");
        let mut cx = cx.borrow_mut();
        assert!(cx.hal_session_turn(1_000_000, true));
        let submitted = cx.frame_submission_serial();
        if submitted != 0 && cx.frame_completion_serial() == submitted
            && cx.pipelines_pending() == 0 && cx.pending_async_loads().is_empty()
            && glyphs_ready.get() {
            if let Some(pixels) = hal.window_pixels(info.session, None) { break pixels; }
        }
    };
    hal.close(info.session);
    std::fs::write(path, hal_api::automation::png_rgba(pixels.w, pixels.h, &pixels.rgba)).unwrap();
}
