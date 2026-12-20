//! Slice 5 renderer SVG tests & Cross-Backend Parity Gate:
//! - Styled inline SVG + black default fill + zero-clone `Arc<SvgDocument>` sharing
//! - Two-tier classification (`GpuDirect` vs `RasterCached`) and cached Tier-2 texture reuse
//! - `remove_svg` reclaiming `WebResourceStore` + `DisplayListPainter` GPU draw & raster caches
//! - Cross-backend parity matrix verifying tiering, `makepad-web-paint` software output,
//!   and `DisplayListPainter` GPU submission across icons, fill-rules, gradients, dashes,
//!   `preserveAspectRatio`, `<style>`, `<use>`, `<clipPath>`, `<mask>`, `<filter>`, `<pattern>`, `<text>`.

#![forbid(unsafe_code)]

use makepad_svg::document::SvgPaint;
use makepad_web_paint::rasterize_svg_document;
use makepad_web_renderer::draw_web_box::DrawWebSvg;
use makepad_web_renderer::{
    classify_svg_tier, script_mod, DisplayListPainter, SvgRenderTier, WebResourceStore,
};
use makepad_web_types::{Color, DisplayItem, DisplayList, Rect, Size, SvgHandle};
use makepad_widgets::makepad_draw::cx_draw::CxDraw;
use makepad_widgets::test_cx::{checkout_test_cx, on_test_cx, PooledCx};
use makepad_widgets::*;
use std::sync::Arc;

fn test_cx() -> PooledCx {
    checkout_test_cx(|vm| {
        makepad_widgets::script_mod(vm);
        script_mod(vm);
    })
}

fn paint_list(cx: &mut Cx, painter: &mut DisplayListPainter, list: &DisplayList, store: &mut WebResourceStore) {
    let pass = DrawPass::new(cx);
    let size = dvec2(list.viewport.width.max(64.0) as f64, list.viewport.height.max(64.0) as f64);
    pass.set_size(cx, size);
    let mut draw_list = DrawList2d::new(cx);
    let event = DrawEvent::default();
    let mut draw = CxDraw::new(cx, &event);
    let mut drawing = Cx2d::new(&mut draw);
    drawing.begin_pass(&pass, None);
    draw_list.begin_always(&mut drawing);
    drawing.begin_root_turtle(size, Layout::flow_down());
    painter.paint(&mut drawing, dvec2(0.0, 0.0), list, store);
    drawing.end_pass_sized_turtle();
    draw_list.end(&mut drawing);
    drawing.end_pass(&pass);
}

fn svg_list(handle: SvgHandle, w: f32, h: f32) -> DisplayList {
    DisplayList {
        viewport: Size::new(w, h),
        content_size: Size::new(w, h),
        background: Color::WHITE,
        items: vec![DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, w, h), svg: handle }],
        ..Default::default()
    }
}

#[test]
fn live_renderer_renders_styled_inline_svg_and_black_default_fill() {
    on_test_cx(|| {
        let mut cx = test_cx();
        let mut store = WebResourceStore::new();
        let handle = SvgHandle((1u64 << 63) | 11);
        let styled_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
            <style>.accent { fill: #22aa44; }</style>
            <rect x="0" y="0" width="32" height="64"/>
            <rect class="accent" x="32" y="0" width="32" height="64"/>
        </svg>"##;
        let (w, h) = store.put_svg(handle, styled_svg).expect("styled inline SVG must parse");
        assert_eq!((w, h), (64.0, 64.0));

        // Case-insensitive `<SVG>` root must also parse under Slice 5.
        let upper_handle = SvgHandle(12);
        assert!(store.put_svg(upper_handle, "<SVG width='20' height='20'><RECT width='20' height='20'/></SVG>").is_ok());

        let web_svg = store.svg(handle).expect("stored SVG");
        assert_eq!(web_svg.tier, SvgRenderTier::GpuDirect);
        assert!(web_svg.doc.default_fill_black, "web SVGs must default to black fill");
        assert_eq!(web_svg.doc.nodes.len(), 2);
        assert_eq!(
            web_svg.doc.nodes[0].style.fill,
            Some(SvgPaint::Color(0.0, 0.0, 0.0, 1.0)),
            "unfilled <rect> must default to black, not white"
        );
        match &web_svg.doc.nodes[1].style.fill {
            Some(SvgPaint::Color(r, g, b, a)) => {
                assert!((*r - 0x22 as f32 / 255.0).abs() < 0.01);
                assert!((*g - 0xaa as f32 / 255.0).abs() < 0.01);
                assert!((*b - 0x44 as f32 / 255.0).abs() < 0.01);
                assert!((*a - 1.0).abs() < 0.01);
            }
            other => panic!("expected CSS .accent fill #22aa44, got {other:?}"),
        }

        // Verify zero-clone Arc sharing when DisplayListPainter caches DrawWebSvg.
        let doc_arc = Arc::clone(&web_svg.doc);
        assert_eq!(Arc::strong_count(&doc_arc), 2);
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let list = svg_list(handle, 64.0, 64.0);
        paint_list(&mut cx, &mut painter, &list, &mut store);
        assert_eq!(painter.missing_resources, 0);
        assert_eq!(painter.svg_cache_counts(), (1, 0), "GpuDirect SVG must populate svg_draws, not svg_rasters");
        assert_eq!(
            Arc::strong_count(&doc_arc),
            3,
            "DrawWebSvg must hold a shared Arc<SvgDocument> with zero deep-cloning"
        );

        // Verify DrawWebSvg inherits f32 grad_eval_pos shader cleanly on all 4 GPU backends.
        let svg_draw = cx.with_vm(DrawWebSvg::script_new_with_default);
        let shader_id = svg_draw.draw_vars.draw_shader_id.expect("DrawWebSvg shader");
        cx.with_vm(|vm| {
            let program = vm.cx().draw_shaders[shader_id.index].mapping.source.as_object();
            for backend in ["metal", "hlsl", "glsl", "wgsl"] {
                let src = script_eval!(vm, {mod.shader.test_compile_draw_source(#(program), #(backend), false)});
                let src = vm.heap().string_with(src, |_, s| s.to_string()).expect("shader source");
                assert!(!src.starts_with("ERRORS:"), "DrawWebSvg failed on {backend}: {src}");
                assert!(src.contains("grad_eval_pos"), "DrawWebSvg on {backend} must compile grad_eval_pos");
            }
        });
    });
}

#[test]
fn live_renderer_tiers_complex_filter_mask_svg_to_cached_texture() {
    on_test_cx(|| {
        let mut cx = test_cx();
        let mut store = WebResourceStore::new();
        let handle = SvgHandle((1u64 << 63) | 21);
        let complex_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
            <defs>
                <filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="64" height="64">
                    <feFlood flood-color="#008000"/>
                </filter>
                <mask id="m">
                    <rect x="0" y="0" width="32" height="64" fill="white"/>
                </mask>
            </defs>
            <rect width="64" height="64" fill="red" filter="url(#f)" mask="url(#m)"/>
        </svg>"##;
        store.put_svg(handle, complex_svg).expect("complex SVG parses");
        let gen1 = store.svg(handle).unwrap().generation;
        assert_eq!(store.svg(handle).unwrap().tier, SvgRenderTier::RasterCached);

        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let list = svg_list(handle, 64.0, 64.0);
        paint_list(&mut cx, &mut painter, &list, &mut store);
        assert_eq!(painter.missing_resources, 0);
        assert_eq!(painter.svg_cache_counts(), (0, 1), "complex filter+mask SVG must cache as Tier-2 texture");

        // Second paint at the same size reuses the cached texture (still 1 entry).
        paint_list(&mut cx, &mut painter, &list, &mut store);
        assert_eq!(painter.svg_cache_counts(), (0, 1), "second paint must reuse cached Tier-2 texture");

        // Updating the same handle bumps generation and replaces the stale cached texture.
        let updated_svg = complex_svg.replace("#008000", "#0000ff");
        store.put_svg(handle, &updated_svg).unwrap();
        assert_ne!(store.svg(handle).unwrap().generation, gen1);
        paint_list(&mut cx, &mut painter, &list, &mut store);
        assert_eq!(painter.svg_cache_counts(), (0, 1), "stale generation must be evicted and replaced");
    });
}

#[test]
fn remove_svg_reclaims_web_resource_and_draw_cache() {
    on_test_cx(|| {
        let mut cx = test_cx();
        let mut store = WebResourceStore::new();
        let gpu_h = SvgHandle((1u64 << 63) | 31);
        let ras_h = SvgHandle((1u64 << 63) | 32);
        store.put_svg(gpu_h, "<svg width='40' height='40'><rect width='40' height='40' fill='green'/></svg>").unwrap();
        store.put_svg(
            ras_h,
            "<svg width='40' height='40'><defs><clipPath id='c'><circle cx='20' cy='20' r='15'/></clipPath></defs><rect width='40' height='40' fill='blue' clip-path='url(#c)'/></svg>",
        ).unwrap();

        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let list = DisplayList {
            viewport: Size::new(100.0, 60.0),
            content_size: Size::new(100.0, 60.0),
            background: Color::WHITE,
            items: vec![
                DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, 40.0, 40.0), svg: gpu_h },
                DisplayItem::DrawSvg { rect: Rect::new(50.0, 0.0, 40.0, 40.0), svg: ras_h },
            ],
            ..Default::default()
        };
        paint_list(&mut cx, &mut painter, &list, &mut store);
        assert_eq!(painter.svg_cache_counts(), (1, 1));
        assert!(store.svg(gpu_h).is_some() && store.svg(ras_h).is_some());

        // Reclaim Tier-1 GPU SVG.
        store.remove_svg(gpu_h);
        painter.remove_svg(gpu_h);
        assert!(store.svg(gpu_h).is_none());
        assert_eq!(painter.svg_cache_counts(), (0, 1));

        // Reclaim Tier-2 RasterCached SVG.
        store.remove_svg(ras_h);
        painter.remove_svg(ras_h);
        assert!(store.svg(ras_h).is_none());
        assert_eq!(painter.svg_cache_counts(), (0, 0));
    });
}

#[test]
fn cross_backend_svg_parity_matrix() {
    struct Case {
        name: &'static str,
        svg: &'static str,
        expected_tier: SvgRenderTier,
        check_software: fn(&makepad_web_paint::RgbaFramebuffer),
    }

    let cases: &[Case] = &[
        Case {
            name: "icon_default_black_and_style",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <style>.g { fill: #008000; }</style>
                <rect x="0" y="0" width="32" height="64"/>
                <rect class="g" x="32" y="0" width="32" height="64"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert_eq!(fb.pixel(16, 32), Color::BLACK);
                assert_eq!(fb.pixel(48, 32), Color::rgb(0, 128, 0));
            },
        },
        Case {
            name: "fill_rule_evenodd_vs_nonzero",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <path fill="#ff0000" fill-rule="evenodd" d="M 4 4 H 60 V 60 H 4 Z M 18 18 H 46 V 46 H 18 Z"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert_eq!(fb.pixel(10, 32), Color::rgb(255, 0, 0), "outer ring filled");
                assert_eq!(fb.pixel(32, 32).a, 0, "inner evenodd hole transparent");
            },
        },
        Case {
            name: "linear_gradient_percent_repeat_alpha",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <defs>
                    <linearGradient id="lg" x1="0%" y1="0%" x2="50%" y2="0%" spreadMethod="repeat">
                        <stop offset="0%" stop-color="#ff0000" stop-opacity="1"/>
                        <stop offset="100%" stop-color="#0000ff" stop-opacity="0.5"/>
                    </linearGradient>
                </defs>
                <rect width="64" height="64" fill="url(#lg)"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert!(fb.pixel(1, 32).r > 230, "start of first period is red");
                assert!(fb.pixel(33, 32).r > 230, "repeat restarts red at x=32");
                assert!(fb.pixel(30, 32).b > 200 && fb.pixel(30, 32).a < 180, "end of period is semi-transparent blue");
            },
        },
        Case {
            name: "radial_gradient_focal_reflect",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <defs>
                    <radialGradient id="rg" cx="0.5" cy="0.5" r="0.5" fx="0.25" fy="0.5" spreadMethod="reflect">
                        <stop offset="0%" stop-color="#00ff00"/>
                        <stop offset="100%" stop-color="#0000ff"/>
                    </radialGradient>
                </defs>
                <rect width="64" height="64" fill="url(#rg)"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert!(fb.pixel(16, 32).g > 230, "focal point is green");
                assert!(fb.pixel(56, 32).b > 180, "far edge shifts to blue");
            },
        },
        Case {
            name: "dashed_stroke_and_joins",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <line x1="4" y1="32" x2="60" y2="32" stroke="#008000" stroke-width="8" stroke-dasharray="12 12"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert_eq!(fb.pixel(10, 32), Color::rgb(0, 128, 0), "first dash covered");
                assert_eq!(fb.pixel(22, 32).a, 0, "dash gap transparent");
            },
        },
        Case {
            name: "preserve_aspect_ratio_xmin_ymin",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 32 64" preserveAspectRatio="xMinYMin meet">
                <rect width="32" height="64" fill="#008000"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert_eq!(fb.pixel(16, 32), Color::rgb(0, 128, 0), "left half aligned to xMin");
                assert_eq!(fb.pixel(48, 32).a, 0, "right half empty");
            },
        },
        Case {
            name: "use_with_current_color",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64" color="#0000ff">
                <defs><rect id="r" width="32" height="32" fill="currentColor"/></defs>
                <use href="#r" x="16" y="16"/>
            </svg>"##,
            expected_tier: SvgRenderTier::GpuDirect,
            check_software: |fb| {
                assert_eq!(fb.pixel(32, 32), Color::rgb(0, 0, 255));
                assert_eq!(fb.pixel(4, 4).a, 0);
            },
        },
        Case {
            name: "clip_path_tier2",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <defs><clipPath id="c"><circle cx="32" cy="32" r="20"/></clipPath></defs>
                <rect width="64" height="64" fill="#008000" clip-path="url(#c)"/>
            </svg>"##,
            expected_tier: SvgRenderTier::RasterCached,
            check_software: |fb| {
                assert_eq!(fb.pixel(32, 32), Color::rgb(0, 128, 0));
                assert_eq!(fb.pixel(4, 4).a, 0);
            },
        },
        Case {
            name: "mask_tier2",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <defs><mask id="m"><rect x="0" y="0" width="32" height="64" fill="white"/></mask></defs>
                <rect width="64" height="64" fill="#0000ff" mask="url(#m)"/>
            </svg>"##,
            expected_tier: SvgRenderTier::RasterCached,
            check_software: |fb| {
                assert_eq!(fb.pixel(16, 32), Color::rgb(0, 0, 255));
                assert_eq!(fb.pixel(48, 32).a, 0);
            },
        },
        Case {
            name: "filter_tier2",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <defs><filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="64" height="64"><feFlood flood-color="#008000"/></filter></defs>
                <rect width="64" height="64" fill="red" filter="url(#f)"/>
            </svg>"##,
            expected_tier: SvgRenderTier::RasterCached,
            check_software: |fb| {
                assert_eq!(fb.pixel(32, 32), Color::rgb(0, 128, 0));
            },
        },
        Case {
            name: "pattern_tier2",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <defs><pattern id="p" width="16" height="16" patternUnits="userSpaceOnUse"><rect width="8" height="16" fill="#008000"/></pattern></defs>
                <rect width="64" height="64" fill="url(#p)"/>
            </svg>"##,
            expected_tier: SvgRenderTier::RasterCached,
            check_software: |fb| {
                assert_eq!(fb.pixel(4, 32), Color::rgb(0, 128, 0));
                assert_eq!(fb.pixel(12, 32).a, 0);
            },
        },
        Case {
            name: "overlapping_group_opacity_tier2",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <g opacity="0.5"><rect x="0" y="0" width="48" height="64" fill="#ff0000"/><rect x="16" y="0" width="48" height="64" fill="#0000ff"/></g>
            </svg>"##,
            expected_tier: SvgRenderTier::RasterCached,
            check_software: |fb| {
                // Isolated group opacity 0.5 over opaque blue over red yields pure blue at alpha ~128 (zero red bleed).
                let p = fb.pixel(32, 32);
                assert_eq!(p.r, 0, "group opacity must composite children before scaling alpha: {p:?}");
                assert!(p.b > 240 && (120..=136).contains(&p.a), "overlap must be 50% blue: {p:?}");
            },
        },
        Case {
            name: "text_tier2",
            svg: r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
                <text x="8" y="40" font-family="Ahem" font-size="24" fill="#008000">X</text>
            </svg>"##,
            expected_tier: SvgRenderTier::RasterCached,
            check_software: |fb| {
                assert_eq!(fb.pixel(16, 30), Color::rgb(0, 128, 0));
            },
        },
    ];

    on_test_cx(|| {
        let mut cx = test_cx();
        let mut store = WebResourceStore::new();
        let mut painter = cx.with_vm(DisplayListPainter::script_new_with_default);
        let mut expected_gpu = 0usize;
        let mut expected_ras = 0usize;

        for (i, case) in cases.iter().enumerate() {
            let handle = SvgHandle((1u64 << 63) | (1000 + i as u64));
            store.put_svg(handle, case.svg).unwrap_or_else(|e| panic!("{}: {e}", case.name));
            let web_svg = store.svg(handle).unwrap();
            assert_eq!(
                classify_svg_tier(&web_svg.doc),
                case.expected_tier,
                "case '{}' classified to wrong tier",
                case.name
            );
            assert_eq!(web_svg.tier, case.expected_tier, "stored tier mismatch for '{}'", case.name);

            // Software reference output check on the exact same shared Arc<SvgDocument>.
            let fb = rasterize_svg_document(&web_svg.doc, 64, 64, true);
            (case.check_software)(&fb);

            // Live GPU pipeline check (DrawWebSvg for Tier 1, SvgRasterCache + DrawWebTexture for Tier 2).
            let list = svg_list(handle, 64.0, 64.0);
            paint_list(&mut cx, &mut painter, &list, &mut store);
            assert_eq!(painter.missing_resources, 0, "case '{}' reported missing resources", case.name);
            match case.expected_tier {
                SvgRenderTier::GpuDirect => expected_gpu += 1,
                SvgRenderTier::RasterCached => expected_ras += 1,
            }
        }
        assert_eq!(
            painter.svg_cache_counts(),
            (expected_gpu, expected_ras),
            "every Tier-1 SVG must populate svg_draws and every Tier-2 SVG must populate svg_rasters"
        );
    });
}
