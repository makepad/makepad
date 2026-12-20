//! Slice 4 software SVG tests: cycle protection, O(W*H) separable morphology,
//! Sobel alpha-bump lighting (`fePointLight`/`feSpotLight`/`feDistantLight`),
//! `<text>`/`<tspan>` `text-anchor` + `TextMeasurer`, radial focal gradients,
//! CSS combinators, stroke joins, dotted dashes, and core SVG filter/pattern/clip regressions.

#![forbid(unsafe_code)]

use makepad_web_paint::{
    rasterize_display_list, rasterize_svg_document, rasterize_svg_document_with_measurer,
    SoftwareResources, SvgPicture,
};
use makepad_web_types::{
    Color, DisplayItem, DisplayList, FontMetrics, FontSpec, Rect, Size, SvgHandle, TextMeasurer,
};
use std::time::Instant;

fn draw_svg_fb(svg: &str, w: f32, h: f32, bg: Color) -> makepad_web_paint::RgbaFramebuffer {
    let mut res = SoftwareResources::default();
    let handle = SvgHandle((1u64 << 63) | 7);
    res.put_svg(handle, svg);
    assert!(res.svgs.contains_key(&handle), "SVG should parse");
    let list = DisplayList {
        viewport: Size::new(w, h),
        content_size: Size::ZERO,
        background: bg,
        items: vec![DisplayItem::DrawSvg { rect: Rect::new(0.0, 0.0, w, h), svg: handle }],
        ..Default::default()
    };
    rasterize_display_list(&list, &res)
}

#[test]
fn software_svg_cyclic_mask_clip_pattern_feimage_never_overflows() {
    let cases = [
        // Cyclic <mask> -> <mask>
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <defs>
                <mask id="m1"><rect width="64" height="64" fill="white" mask="url(#m2)"/></mask>
                <mask id="m2"><rect width="64" height="64" fill="white" mask="url(#m1)"/></mask>
            </defs>
            <rect width="64" height="64" fill="green" mask="url(#m1)"/>
        </svg>"##,
        // Cyclic <clipPath> -> <clipPath>
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <defs>
                <clipPath id="c1" clip-path="url(#c2)"><rect width="64" height="64"/></clipPath>
                <clipPath id="c2" clip-path="url(#c1)"><rect width="64" height="64"/></clipPath>
            </defs>
            <rect width="64" height="64" fill="blue" clip-path="url(#c1)"/>
        </svg>"##,
        // Cyclic <pattern> -> <pattern>
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <defs>
                <pattern id="p1" width="16" height="16" patternUnits="userSpaceOnUse">
                    <rect width="16" height="16" fill="url(#p2)"/>
                </pattern>
                <pattern id="p2" width="16" height="16" patternUnits="userSpaceOnUse">
                    <rect width="16" height="16" fill="url(#p1)"/>
                </pattern>
            </defs>
            <rect width="64" height="64" fill="url(#p1)"/>
        </svg>"##,
        // Cyclic <feImage href="#box"/> inside filter applied to #box
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <defs>
                <filter id="f1" filterUnits="userSpaceOnUse" x="0" y="0" width="64" height="64">
                    <feImage href="#box"/>
                </filter>
            </defs>
            <rect id="box" width="64" height="64" fill="red" filter="url(#f1)"/>
        </svg>"##,
        // Cyclic <use> -> <use>
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64">
            <defs>
                <g id="u1"><use href="#u2"/></g>
                <g id="u2"><use href="#u1"/></g>
            </defs>
            <use href="#u1"/>
        </svg>"##,
    ];
    for (i, src) in cases.iter().enumerate() {
        let pic = SvgPicture::parse(src).unwrap_or_else(|| panic!("case {i} failed to parse"));
        let fb = rasterize_svg_document(&pic.doc, 64, 64, true);
        assert_eq!((fb.width, fb.height), (64, 64), "case {i} must complete cleanly");
    }
}

#[test]
fn software_svg_morphology_radius_64_finishes_under_5ms() {
    let dilate_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
        <defs>
            <filter id="d" filterUnits="userSpaceOnUse" x="0" y="0" width="128" height="128">
                <feMorphology operator="dilate" radius="64"/>
            </filter>
        </defs>
        <rect x="60" y="60" width="8" height="8" fill="#00ff00" filter="url(#d)"/>
    </svg>"##;
    let erode_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
        <defs>
            <filter id="e" filterUnits="userSpaceOnUse" x="0" y="0" width="128" height="128">
                <feMorphology operator="erode" radius="64"/>
            </filter>
        </defs>
        <rect x="32" y="32" width="64" height="64" fill="#ff0000" filter="url(#e)"/>
    </svg>"##;

    let pic_d = SvgPicture::parse(dilate_svg).unwrap();
    let pic_e = SvgPicture::parse(erode_svg).unwrap();
    // Warm up once, then measure the radius-64 separable monotonic-deque filter.
    let _ = rasterize_svg_document(&pic_d.doc, 128, 128, true);
    let t0 = Instant::now();
    let fb_d = rasterize_svg_document(&pic_d.doc, 128, 128, true);
    let dt = t0.elapsed();
    assert!(
        dt.as_secs_f64() * 1000.0 < 5.0,
        "radius-64 feMorphology must finish under 5ms (O(W*H) deque), took {:.2}ms",
        dt.as_secs_f64() * 1000.0
    );
    assert_eq!(fb_d.pixel(10, 10), Color::rgb(0, 255, 0), "dilate radius 64 expands center rect to corners");
    assert_eq!(fb_d.pixel(118, 118), Color::rgb(0, 255, 0));

    let fb_e = rasterize_svg_document(&pic_e.doc, 128, 128, true);
    assert_eq!(fb_e.pixel(64, 64).a, 0, "erode radius 64 eliminates 64x64 interior");
}

#[test]
fn software_svg_lighting_responds_to_alpha_bump_and_point_light() {
    // 1. Distant light from azimuth=0 (+X), elevation=30 over a blurred alpha circle:
    //    the right edge slopes down toward +X (normal points +X -> bright),
    //    the left edge slopes down toward -X (normal points -X -> dark).
    let distant_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
        <defs>
            <filter id="lit" filterUnits="userSpaceOnUse" x="0" y="0" width="100" height="100" color-interpolation-filters="sRGB">
                <feGaussianBlur in="SourceAlpha" stdDeviation="6" result="bump"/>
                <feDiffuseLighting in="bump" surfaceScale="12" diffuseConstant="1" lighting-color="white">
                    <feDistantLight azimuth="0" elevation="30"/>
                </feDiffuseLighting>
            </filter>
        </defs>
        <circle cx="50" cy="50" r="24" fill="black" filter="url(#lit)"/>
    </svg>"##;
    let fb_dist = draw_svg_fb(distant_svg, 100.0, 100.0, Color::BLACK);
    let left_slope = fb_dist.pixel(26, 50).r;
    let right_slope = fb_dist.pixel(74, 50).r;
    assert!(
        right_slope > left_slope + 40,
        "Sobel alpha-bump normal must make right slope ({right_slope}) much brighter than left slope ({left_slope}) under azimuth=0"
    );

    // 2. Point light at (15, 50, 20): pixels under the light must be brighter than pixels at x=90.
    let point_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
        <defs>
            <filter id="pt" filterUnits="userSpaceOnUse" x="0" y="0" width="100" height="100" color-interpolation-filters="sRGB">
                <feDiffuseLighting in="SourceAlpha" surfaceScale="1" diffuseConstant="1" lighting-color="white">
                    <fePointLight x="15" y="50" z="20"/>
                </feDiffuseLighting>
            </filter>
        </defs>
        <rect x="0" y="0" width="100" height="100" fill="black" filter="url(#pt)"/>
    </svg>"##;
    let fb_pt = draw_svg_fb(point_svg, 100.0, 100.0, Color::BLACK);
    let near = fb_pt.pixel(15, 50).r;
    let far = fb_pt.pixel(90, 50).r;
    assert!(near > far + 80, "fePointLight must fall off with angle: near={near}, far={far}");

    // 3. Spot light pointing straight down at (50, 50) with tight limitingConeAngle=25:
    //    center receives specular highlight, corner outside cone is dark.
    let spot_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
        <defs>
            <filter id="sp" filterUnits="userSpaceOnUse" x="0" y="0" width="100" height="100" color-interpolation-filters="sRGB">
                <feSpecularLighting in="SourceAlpha" surfaceScale="1" specularConstant="1" specularExponent="8" lighting-color="white">
                    <feSpotLight x="50" y="50" z="40" pointsAtX="50" pointsAtY="50" pointsAtZ="0" specularExponent="2" limitingConeAngle="25"/>
                </feSpecularLighting>
            </filter>
        </defs>
        <rect x="0" y="0" width="100" height="100" fill="black" filter="url(#sp)"/>
    </svg>"##;
    let fb_sp = draw_svg_fb(spot_svg, 100.0, 100.0, Color::BLACK);
    assert!(fb_sp.pixel(50, 50).r > 200, "spot center must be brightly lit: {:?}", fb_sp.pixel(50, 50));
    assert_eq!(fb_sp.pixel(5, 5).r, 0, "corner outside limitingConeAngle must be unlit");
}

struct RecordingMeasurer {
    calls: usize,
}
impl TextMeasurer for RecordingMeasurer {
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        self.calls += 1;
        text.chars().count() as f32 * font.size_px
    }
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        let s = font.size_px;
        FontMetrics { ascent: s * 0.8, descent: s * 0.2, line_height: s }
    }
}

#[test]
fn svg_text_tspan_anchor_and_custom_text_measurer() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60" viewBox="0 0 120 60">
        <text x="60" y="30" font-family="Ahem" font-size="20" text-anchor="middle" fill="#008000">A<tspan fill="#0000ff">B</tspan></text>
    </svg>"##;
    let pic = SvgPicture::parse(svg).unwrap();
    let mut measurer = RecordingMeasurer { calls: 0 };
    let fb = rasterize_svg_document_with_measurer(&pic.doc, 120, 60, true, &mut measurer);
    assert!(measurer.calls >= 2, "must dispatch both text/tspan runs through custom TextMeasurer");
    // Two 20px-wide Ahem glyphs centered at x=60 occupy x=[40..60] (green) and x=[60..80] (blue).
    assert_eq!(fb.pixel(50, 22), Color::rgb(0, 128, 0), "first glyph centered left of x=60");
    assert_eq!(fb.pixel(70, 22), Color::rgb(0, 0, 255), "tspan glyph centered right of x=60");
    assert_eq!(fb.pixel(20, 22).a, 0, "outside centered text remains transparent");
}

#[test]
fn svg_radial_focal_gradient_spread_css_combinators_and_dotted_dashes() {
    // Radial gradient with shifted focal point (fx=0.25, fy=0.5) + CSS combinator `g > rect`
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
        <style>
            g > rect.target { fill: url(#rg); }
        </style>
        <defs>
            <radialGradient id="rg" cx="0.5" cy="0.5" r="0.5" fx="0.2" fy="0.5" spreadMethod="reflect">
                <stop offset="0%" stop-color="#ff0000"/>
                <stop offset="100%" stop-color="#0000ff"/>
            </radialGradient>
        </defs>
        <g><rect class="target" x="0" y="0" width="100" height="100" fill="black"/></g>
    </svg>"##;
    let fb = draw_svg_fb(svg, 100.0, 100.0, Color::WHITE);
    let at_focal = fb.pixel(20, 50);
    let opposite = fb.pixel(80, 50);
    assert!(at_focal.r > 230 && at_focal.b < 30, "focal point (20,50) must be red: {at_focal:?}");
    assert!(opposite.b > at_focal.b + 100, "far from focal (80,50) must shift toward blue: {opposite:?}");

    // Dotted dash (`stroke-dasharray="0 20" stroke-linecap="round"`) draws round dots at multiples of 20.
    let dash_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="40" viewBox="0 0 100 40">
        <line x1="10" y1="20" x2="90" y2="20" stroke="#008000" stroke-width="8"
              stroke-dasharray="0 20" stroke-linecap="round"/>
    </svg>"##;
    let fb_dash = draw_svg_fb(dash_svg, 100.0, 40.0, Color::WHITE);
    assert_eq!(fb_dash.pixel(10, 20), Color::rgb(0, 128, 0), "zero-length dash with round cap renders dot at x=10");
    assert_eq!(fb_dash.pixel(30, 20), Color::rgb(0, 128, 0), "second dot at x=30");
    assert_eq!(fb_dash.pixel(20, 20), Color::WHITE, "gap between dots stays white");
}

#[test]
fn svg_percentage_rects_viewbox_and_diagonal_stroke() {
    let fb = draw_svg_fb(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" preserveAspectRatio="none">
            <rect width="100%" height="100%" fill="#008000"/>
            <line x1="10" y1="10" x2="90" y2="90" stroke="#ff0000" stroke-width="10"/>
        </svg>"##,
        100.0, 100.0, Color::WHITE,
    );
    assert_eq!(fb.pixel(10, 90), Color::rgb(0, 128, 0));
    assert_eq!(fb.pixel(50, 50), Color::rgb(255, 0, 0));
}

#[test]
fn svg_pattern_transform_origin_and_basic_shape_clip() {
    let fb = draw_svg_fb(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100">
            <defs>
                <pattern id="p" width="20" height="20" patternUnits="userSpaceOnUse">
                    <rect width="10" height="20" fill="#008000"/>
                </pattern>
            </defs>
            <rect width="100" height="100" fill="url(#p)" clip-path="inset(10px 10px 10px 10px)"/>
        </svg>"##,
        100.0, 100.0, Color::WHITE,
    );
    assert_eq!(fb.pixel(5, 5), Color::WHITE, "outside inset clip");
    assert_eq!(fb.pixel(25, 25), Color::rgb(0, 128, 0), "inside pattern green stripe");
    assert_eq!(fb.pixel(35, 25), Color::WHITE, "inside pattern transparent gap");
}

#[test]
fn svg_filter_flood_offset_colormatrix_and_feimage() {
    let fb = draw_svg_fb(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="80" viewBox="0 0 80 80">
            <defs>
                <filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="80" height="80" color-interpolation-filters="sRGB">
                    <feFlood flood-color="#008000" x="10" y="10" width="30" height="30" result="fl"/>
                    <feOffset in="fl" dx="20" dy="20"/>
                </filter>
            </defs>
            <rect width="80" height="80" fill="red" filter="url(#f)"/>
        </svg>"##,
        80.0, 80.0, Color::WHITE,
    );
    assert_eq!(fb.pixel(15, 15), Color::WHITE, "original flood area shifted out");
    assert_eq!(fb.pixel(45, 45), Color::rgb(0, 128, 0), "offset flood lands at (30..60, 30..60)");
}

/// A lighting primitive without a light source child is in error: its result is transparent
/// black, as `effect-reference-lighting-no-light` expects. The filter's sRGB space is
/// inherited from the root `<svg>`, so the colour matrix's 0.502 green lands as 128.
#[test]
fn svg_lighting_without_light_source_renders_spec_fallback() {
    for prim in ["feDiffuseLighting", "feSpecularLighting"] {
        let svg = format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" color-interpolation-filters="sRGB">
            <filter id="f" x="0" y="0" width="1" height="1">
                <{prim} lighting-color="blue"/>
                <feColorMatrix values="1 0 0 0 0, 0 1 0 0 0.502, 0 0 1 0 0, 0 0 0 0 1"/>
            </filter>
            <rect width="20" height="20" fill="red" filter="url(#f)"/>
        </svg>"##);
        let fb = draw_svg_fb(&svg, 20.0, 20.0, Color::WHITE);
        assert_eq!(fb.pixel(10, 10), Color::rgb(0, 128, 0), "{prim} without a light: transparent black, then the matrix in sRGB");
    }
}

/// `baseFrequency` with one negative axis is an error for the whole attribute: both axes take
/// the initial 0, so fractal noise is a flat 0.5 grey and turbulence is transparent black.
#[test]
fn svg_turbulence_rejects_single_negative_frequency_axis() {
    for (freq, kind, expect) in [("-1 1", "fractalNoise", 128u8), ("1 -1", "fractalNoise", 128), ("-1 1", "turbulence", 0)] {
        let svg = format!(r##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20" color-interpolation-filters="sRGB">
            <filter id="f" x="0" y="0" width="1" height="1">
                <feTurbulence type="{kind}" baseFrequency="{freq}"/>
                <feColorMatrix values="1 0 0 0 0, 0 1 0 0 0, 0 0 1 0 0, 0 0 0 0 1"/>
            </filter>
            <rect width="20" height="20" fill="red" filter="url(#f)"/>
        </svg>"##);
        let fb = draw_svg_fb(&svg, 20.0, 20.0, Color::WHITE);
        let (a, b) = (fb.pixel(3, 4), fb.pixel(15, 12));
        assert_eq!(a, b, "{kind} {freq}: no noise along either axis");
        assert!(a.r.abs_diff(expect) <= 1, "{kind} {freq}: flat level {} (expected {expect})", a.r);
    }
}

/// `<foreignObject>` HTML content is styled by the SVG's `<style>` and inline styles, placed at
/// its `x`/`y` under the viewBox transform, and clipped to its `width × height`.
#[test]
fn svg_foreign_object_renders_with_xy_offset_and_clip() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40" viewBox="10 10 40 40">
        <style>.g { background-color: rgb(0, 128, 0); }</style>
        <foreignObject x="10" y="20" width="20" height="10">
            <div xmlns="http://www.w3.org/1999/xhtml" class="g" style="width: 30px; height: 10px"></div>
        </foreignObject>
    </svg>"##;
    let fb = draw_svg_fb(svg, 40.0, 40.0, Color::WHITE);
    let green = Color::rgb(0, 128, 0);
    assert_eq!(fb.pixel(1, 11), green, "content starts at (x, y) minus the viewBox origin");
    assert_eq!(fb.pixel(18, 18), green, "and fills the element's width and height");
    assert_eq!(fb.pixel(5, 5), Color::WHITE, "nothing above y");
    assert_eq!(fb.pixel(25, 15), Color::WHITE, "content wider than the element is clipped to it");
}

/// `<image>` draws an SVG `data:` URL fitted into its rectangle by `preserveAspectRatio`
/// (default `xMidYMid meet`), and a 3D transform on a child is seen through the parent's
/// `perspective`: `translateZ(-40px)` under `perspective: 40px` halves the child about the
/// perspective origin.
#[test]
fn svg_image_data_url_fits_and_child_perspective_scales() {
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
        <image x="0" y="0" width="40" height="20" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='10' height='10'%3E%3Crect width='10' height='10' fill='green'/%3E%3C/svg%3E"/>
    </svg>"##;
    let fb = draw_svg_fb(svg, 40.0, 40.0, Color::WHITE);
    let green = Color::rgb(0, 128, 0);
    assert_eq!(fb.pixel(20, 10), green, "the image is drawn, centred");
    assert_eq!(fb.pixel(5, 10), Color::WHITE, "meet keeps the square picture square: nothing left of it");
    assert_eq!(fb.pixel(20, 30), Color::WHITE, "nothing below the image's rectangle");

    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40" style="perspective: 40px">
        <rect width="40" height="40" fill="green" style="transform: translateZ(-40px)"/>
    </svg>"##;
    let fb = draw_svg_fb(svg, 40.0, 40.0, Color::WHITE);
    assert_eq!(fb.pixel(20, 20), green, "the centre stays covered");
    assert_eq!(fb.pixel(12, 12), green, "the halved rect spans 10..30");
    assert_eq!(fb.pixel(5, 5), Color::WHITE, "the corners are uncovered");
    assert_eq!(fb.pixel(34, 34), Color::WHITE, "on both sides");
}

fn render_filter(primitives: &str, width: u32) -> makepad_web_paint::RgbaFramebuffer {
    let source = format!(r##"<svg width="{width}" height="8">
        <defs>
            <rect id="green" fill="lime" width="4" height="8"/>
            <filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="{width}" height="8" color-interpolation-filters="sRGB">
                {primitives}
            </filter>
        </defs>
        <rect width="4" height="8" fill="red" filter="url(#f)"/>
    </svg>"##);
    let pic = SvgPicture::parse(&source).unwrap();
    rasterize_svg_document(&pic.doc, width, 8, true)
}

#[test]
fn svg_filter_each_primitive_changes_ink() {
    let red = Color::rgb(255, 0, 0);
    let blue = Color::rgb(0, 0, 255);
    let green = Color::rgb(0, 255, 0);
    let cases = [
        (r#"<feFlood flood-color="blue"/>"#, 6, blue),
        (r#"<feFlood flood-color="blue"/><feBlend in2="SourceGraphic" mode="screen"/>"#, 1, Color::rgb(255, 0, 255)),
        (r#"<feColorMatrix values="0 0 0 0 0  1 0 0 0 0  0 0 0 0 0  0 0 0 1 0"/>"#, 1, green),
        (r#"<feComponentTransfer><feFuncB type="linear" intercept="1"/></feComponentTransfer>"#, 1, Color::rgb(255, 0, 255)),
        (r#"<feFlood flood-color="blue"/><feComposite in2="SourceAlpha" operator="out"/>"#, 6, blue),
        (r#"<feConvolveMatrix order="3 1" kernelMatrix="0 0 1" edgeMode="none"/>"#, 4, red),
        (r#"<feDiffuseLighting lighting-color="blue"><feDistantLight elevation="90"/></feDiffuseLighting>"#, 1, blue),
        (r#"<feFlood flood-color="white"/><feDisplacementMap in="SourceGraphic" scale="-4"/>"#, 5, red),
        (r#"<feDropShadow dx="3" dy="0" stdDeviation="0" flood-color="blue"/>"#, 6, blue),
        (r##"<feImage href="#green"/>"##, 1, green),
        (r#"<feFlood flood-color="blue" result="b"/><feMerge><feMergeNode in="SourceGraphic"/><feMergeNode in="b"/></feMerge>"#, 1, blue),
        (r#"<feMorphology operator="dilate" radius="2"/>"#, 5, red),
        (r#"<feOffset dx="4"/>"#, 5, red),
        (r#"<feSpecularLighting lighting-color="lime"><feDistantLight elevation="90"/></feSpecularLighting>"#, 1, green),
        (r#"<feOffset dx="0" width="4"/><feTile/>"#, 7, red),
    ];
    for (primitives, x, expected) in cases {
        assert_eq!(render_filter(primitives, 8).pixel(x, 4), expected, "{primitives}");
    }
    let blur = render_filter(r#"<feGaussianBlur stdDeviation="1"/>"#, 8);
    assert!((1..255).contains(&blur.pixel(4, 4).a));
    let noise = render_filter(r#"<feTurbulence type="fractalNoise" baseFrequency=".17" stitchTiles="stitch"/>"#, 8);
    assert!(noise.pixel(1, 4).g > 0 && noise.pixel(5, 4).a > 0);
    assert_ne!(noise.pixel(1, 4), noise.pixel(5, 4));
}

#[test]
fn oversized_svg_graph_preserves_neighbors_across_tiles_and_nonlocal_inputs() {
    let wide = render_filter(r#"<feOffset dx="2046"/><feGaussianBlur stdDeviation="1"/><feMorphology operator="dilate" radius="1"/>"#, 3073);
    let small = render_filter(r#"<feOffset dx="6"/><feGaussianBlur stdDeviation="1"/><feMorphology operator="dilate" radius="1"/>"#, 16);
    assert!(small.pixel(8, 4).a > 0);
    for x in 0..16 {
        for y in 0..8 {
            assert_eq!(wide.pixel(2040 + x, y), small.pixel(x, y), "at {x}, {y}");
        }
    }
    let repeated = render_filter(r#"<feOffset dx="0" width="4"/><feTile/><feGaussianBlur stdDeviation="1" edgeMode="duplicate"/>"#, 3073);
    assert_eq!(repeated.rgba.chunks_exact(4).filter(|p| *p != [255, 0, 0, 255]).count(), 0);
    let wrap = render_filter(r#"<feGaussianBlur stdDeviation="1" edgeMode="wrap"/>"#, 3073);
    assert!(wrap.pixel(3072, 4).a > 0);
}

#[test]
fn smil_changes_pixels_then_restores_the_original_scene() {
    let pic = SvgPicture::parse(r#"<svg width="8" height="8"><rect width="2" height="8" fill="red">
        <animate attributeName="x" from="0" to="8" dur="2s"/>
    </rect></svg>"#).unwrap();
    let frame = |t| rasterize_svg_document(&std::sync::Arc::new(pic.doc.sampled_at(t)), 8, 8, false);
    assert_eq!(frame(0.).pixel(0, 4), Color::rgb(255, 0, 0));
    assert_eq!(frame(1.).pixel(0, 4).a, 0);
    assert_eq!(frame(1.).pixel(4, 4), Color::rgb(255, 0, 0));
    assert_eq!(frame(2.), frame(0.));
}
