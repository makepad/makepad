//! Slice 3 GPU SVG 2 modernization tests:
//! - `gpu_svg_nonzero_fill_rule_and_dashed_stroke`
//! - `gpu_svg_gradient_opacity_spread_and_large_coords`
//! - `gpu_svg_cyclic_use_terminates_cleanly`
//! - `draw_svg_glyph_reloads_on_handle_change_and_respects_budget`

use makepad_draw::cx_draw::CxDraw;
use makepad_draw::draw_list_2d::{DrawList2d, DrawListExt};
use makepad_draw::makepad_platform::script::res::{CxScriptResource, CxScriptResourceData};
use makepad_draw::svg::{
    parse_svg, parse_svg_with, render_svg, render_svg_with_budget, SvgBudget, SvgParseOptions,
};
use makepad_draw::vector::{
    eval_gpu_gradient_row, pack_vector_vertices, unpack_pair_f16, GRADIENT_TEX_WIDTH,
    VECTOR_FLOATS_PER_VERTEX, VECTOR_PACKED_FLOATS_PER_VERTEX,
};
use makepad_draw::*;
use std::rc::Rc;
use std::sync::Arc;

fn make_cx() -> Cx {
    let mut cx = Cx::new(Box::new(|_, _| {}));
    cx.with_vm(|vm| {
        makepad_platform::script::script_mod(vm);
        makepad_draw::script_mod(vm);
    });
    cx
}

fn new_draw_vector(cx: &mut Cx) -> DrawVector {
    let mut dv = cx.with_vm(|vm| DrawVector::script_new_with_default(vm));
    dv.begin();
    dv.cur_fill_aa = 0.0;
    dv.cur_stroke_aa = 0.0;
    dv
}

/// Tests whether `(px, py)` lies inside any triangle in `dv.acc_verts` / `dv.acc_indices`.
fn mesh_covers_point(dv: &DrawVector, px: f32, py: f32) -> bool {
    let verts = &dv.acc_verts;
    for tri in dv.acc_indices.chunks_exact(3) {
        let (ia, ib, ic) = (
            tri[0] as usize * VECTOR_FLOATS_PER_VERTEX,
            tri[1] as usize * VECTOR_FLOATS_PER_VERTEX,
            tri[2] as usize * VECTOR_FLOATS_PER_VERTEX,
        );
        let (ax, ay) = (verts[ia], verts[ia + 1]);
        let (bx, by) = (verts[ib], verts[ib + 1]);
        let (cx, cy) = (verts[ic], verts[ic + 1]);
        let s1 = (bx - ax) * (py - ay) - (by - ay) * (px - ax);
        let s2 = (cx - bx) * (py - by) - (cy - by) * (px - bx);
        let s3 = (ax - cx) * (py - cy) - (ay - cy) * (px - cx);
        let has_neg = s1 < -1e-4 || s2 < -1e-4 || s3 < -1e-4;
        let has_pos = s1 > 1e-4 || s2 > 1e-4 || s3 > 1e-4;
        if !(has_neg && has_pos) {
            return true;
        }
    }
    false
}

/// Bounding box of all emitted vertices in `dv.acc_verts`.
fn mesh_bbox(dv: &DrawVector) -> (f32, f32, f32, f32) {
    let (mut min_x, mut min_y) = (f32::MAX, f32::MAX);
    let (mut max_x, mut max_y) = (f32::MIN, f32::MIN);
    for rec in dv.acc_verts.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        min_x = min_x.min(rec[0]);
        min_y = min_y.min(rec[1]);
        max_x = max_x.max(rec[0]);
        max_y = max_y.max(rec[1]);
    }
    (min_x, min_y, max_x, max_y)
}

#[test]
fn gpu_svg_nonzero_fill_rule_and_dashed_stroke() {
    let mut cx = make_cx();

    // 1. Default fill-rule (NonZero) vs explicit EvenOdd on nested same-winding squares.
    let nested_d = "M 0 0 L 100 0 L 100 100 L 0 100 Z M 25 25 L 75 25 L 75 75 L 25 75 Z";
    let svg_nonzero = format!(
        r##"<svg viewBox="0 0 100 100"><path d="{nested_d}" fill="#ff0000"/></svg>"##
    );
    let svg_evenodd = format!(
        r##"<svg viewBox="0 0 100 100"><path d="{nested_d}" fill="#ff0000" fill-rule="evenodd"/></svg>"##
    );

    let mut dv_nz = new_draw_vector(&mut cx);
    let doc_nz = parse_svg_with(&svg_nonzero, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_nz, &doc_nz, 0.0, 0.0, 100.0, 100.0, 0.0);
    assert!(mesh_covers_point(&dv_nz, 10.0, 10.0), "NonZero covers outer ring");
    assert!(mesh_covers_point(&dv_nz, 50.0, 50.0), "NonZero fills inner same-winding square");

    let mut dv_eo = new_draw_vector(&mut cx);
    let doc_eo = parse_svg_with(&svg_evenodd, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_eo, &doc_eo, 0.0, 0.0, 100.0, 100.0, 0.0);
    assert!(mesh_covers_point(&dv_eo, 10.0, 10.0), "EvenOdd covers outer ring");
    assert!(!mesh_covers_point(&dv_eo, 50.0, 50.0), "EvenOdd cuts out inner square");

    // 2. Dashed stroke + stroke-dashoffset + zero-length round dots.
    let svg_dash = r##"<svg viewBox="0 0 100 100">
        <line x1="0" y1="50" x2="100" y2="50" stroke="#ff0000" stroke-width="4" stroke-dasharray="10 10"/>
    </svg>"##;
    let mut dv_dash = new_draw_vector(&mut cx);
    let doc_dash = parse_svg_with(svg_dash, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_dash, &doc_dash, 0.0, 0.0, 100.0, 100.0, 0.0);
    assert!(mesh_covers_point(&dv_dash, 5.0, 50.0), "first dash ON at x=5");
    assert!(!mesh_covers_point(&dv_dash, 15.0, 50.0), "first gap OFF at x=15");
    assert!(mesh_covers_point(&dv_dash, 25.0, 50.0), "second dash ON at x=25");

    let svg_dash_off = r##"<svg viewBox="0 0 100 100">
        <line x1="0" y1="50" x2="100" y2="50" stroke="#ff0000" stroke-width="4" stroke-dasharray="10 10" stroke-dashoffset="5"/>
    </svg>"##;
    let mut dv_off = new_draw_vector(&mut cx);
    let doc_off = parse_svg_with(svg_dash_off, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_off, &doc_off, 0.0, 0.0, 100.0, 100.0, 0.0);
    assert!(mesh_covers_point(&dv_off, 2.0, 50.0), "offset dash ON at x=2");
    assert!(!mesh_covers_point(&dv_off, 10.0, 50.0), "offset gap OFF at x=10");
    assert!(mesh_covers_point(&dv_off, 20.0, 50.0), "offset second dash ON at x=20");

    // Zero-length dashes with round cap must produce round dots.
    let svg_dots = r##"<svg viewBox="0 0 60 40">
        <line x1="10" y1="20" x2="50" y2="20" stroke="#0000ff" stroke-width="6" stroke-linecap="round" stroke-dasharray="0 20"/>
    </svg>"##;
    let mut dv_dots = new_draw_vector(&mut cx);
    let doc_dots = parse_svg_with(svg_dots, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_dots, &doc_dots, 0.0, 0.0, 60.0, 40.0, 0.0);
    assert!(mesh_covers_point(&dv_dots, 10.0, 20.0), "round dot at x=10");
    assert!(!mesh_covers_point(&dv_dots, 20.0, 20.0), "empty gap between dots at x=20");
    assert!(mesh_covers_point(&dv_dots, 30.0, 20.0), "round dot at x=30");

    // 3. Anisotropic stroke expansion vs non-scaling-stroke.
    let svg_aniso = r##"<svg viewBox="0 0 120 60">
        <path d="M 10 20 L 40 20 L 40 50" fill="none" stroke="#000" stroke-width="4" transform="scale(2, 0.5)"/>
    </svg>"##;
    let mut dv_aniso = new_draw_vector(&mut cx);
    let doc_aniso = parse_svg_with(svg_aniso, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_aniso, &doc_aniso, 0.0, 0.0, 120.0, 60.0, 0.0);
    // Horizontal segment at y = 20*0.5 = 10 has half-width 2*0.5 = 1 (covers y=10.5, NOT y=12.0).
    // Vertical segment at x = 40*2 = 80 has half-width 2*2 = 4 (covers x=83.0, NOT x=85.0).
    assert!(mesh_covers_point(&dv_aniso, 50.0, 10.5), "horizontal stroke scaled in Y by 0.5");
    assert!(!mesh_covers_point(&dv_aniso, 50.0, 12.0), "horizontal stroke is thin in Y");
    assert!(mesh_covers_point(&dv_aniso, 83.0, 18.0), "vertical stroke scaled in X by 2.0");
    assert!(!mesh_covers_point(&dv_aniso, 85.0, 18.0), "vertical stroke stops past 4px half-width");

    let svg_scaled = r##"<svg viewBox="0 0 200 200">
        <line x1="10" y1="20" x2="40" y2="20" stroke="#000" stroke-width="2" transform="scale(4, 4)"/>
    </svg>"##;
    let mut dv_sc = new_draw_vector(&mut cx);
    let doc_sc = parse_svg_with(svg_scaled, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_sc, &doc_sc, 0.0, 0.0, 200.0, 200.0, 0.0);
    let (_, sy0, _, sy1) = mesh_bbox(&dv_sc);

    let svg_nonscale = r##"<svg viewBox="0 0 200 200">
        <line x1="10" y1="20" x2="40" y2="20" stroke="#000" stroke-width="2" vector-effect="non-scaling-stroke" transform="scale(4, 4)"/>
    </svg>"##;
    let mut dv_ns = new_draw_vector(&mut cx);
    let doc_ns = parse_svg_with(svg_nonscale, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_ns, &doc_ns, 0.0, 0.0, 200.0, 200.0, 0.0);
    let (_, y0, _, y1) = mesh_bbox(&dv_ns);
    let scaled_h = sy1 - sy0;
    let stroke_h = y1 - y0;
    // With default 1px AA fringe, nominal width 2 => ~3.0px total vs scaled width 8 => ~9.0px total.
    assert!(
        (stroke_h - 3.0).abs() < 0.25 && (scaled_h - 9.0).abs() < 0.25,
        "non-scaling-stroke height ({stroke_h}) should stay unscaled (~3px incl. 1px AA) vs scaled ({scaled_h})"
    );

    // 4. Distinct (rx, ry), preserveAspectRatio="none", <style> + web default black fill, and Arc<SvgDocument> sharing.
    let svg_web = r##"<svg viewBox="0 0 100 50" preserveAspectRatio="none">
        <style>.box rect { fill: #00ff00; }</style>
        <g class="box"><rect x="0" y="0" width="100" height="50" rx="30" ry="5"/></g>
        <rect x="40" y="20" width="20" height="10"/>
    </svg>"##;
    let web_doc = Arc::new(parse_svg_with(svg_web, &SvgParseOptions::web()).unwrap());
    let mut dv_web = new_draw_vector(&mut cx);
    render_svg(&mut dv_web, &web_doc, 0.0, 0.0, 200.0, 200.0, 0.0);
    let (bx0, by0, bx1, by1) = mesh_bbox(&dv_web);
    // Default 1px fill AA adds 0.5px fringe per side => 200.0 + 1.0 = 201.0 in both X and Y.
    assert!(
        (bx1 - bx0 - 201.0).abs() < 0.25 && (by1 - by0 - 201.0).abs() < 0.25,
        "preserveAspectRatio=none stretches 100x50 viewBox to full 200x200 target (+1px AA), got {:?}",
        (bx0, by0, bx1, by1)
    );
    // Corner at (2, 10) is outside rx=30 -> x_scaled=60 curve (ellipse excludes top-left corner).
    assert!(!mesh_covers_point(&dv_web, 2.0, 2.0), "rounded rect cuts out corner");
    // Verify <style> colored first rect green and second unstyled rect defaulted to black in web mode.
    let mut saw_green = false;
    let mut saw_black = false;
    for rec in dv_web.acc_verts.chunks_exact(VECTOR_FLOATS_PER_VERTEX) {
        if rec[4] < 0.05 && rec[5] > 0.95 && rec[6] < 0.05 && rec[7] > 0.95 {
            saw_green = true;
        }
        if rec[4] < 0.05 && rec[5] < 0.05 && rec[6] < 0.05 && rec[7] > 0.95 {
            saw_black = true;
        }
    }
    assert!(saw_green, "CSS <style> descendant selector applied green fill");
    assert!(saw_black, "Web mode defaults unspecified fill to black");

    // Verify DrawSvg::load_doc shares Arc<SvgDocument> with zero deep clone.
    let mut draw_svg = cx.with_vm(|vm| DrawSvg::script_new_with_default(vm));
    draw_svg.load_doc(Arc::clone(&web_doc));
    assert_eq!(Arc::strong_count(&web_doc), 2, "DrawSvg holds Arc without cloning SvgDocument");
    assert!(draw_svg.svg_doc.is_none());
    assert!(draw_svg.has_doc());

    // Compat mode keeps white default fill for existing dark-theme Makepad UI icons.
    let compat_doc = parse_svg(r#"<svg viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#);
    let mut dv_compat = new_draw_vector(&mut cx);
    render_svg(&mut dv_compat, &compat_doc, 0.0, 0.0, 10.0, 10.0, 0.0);
    assert!(dv_compat.acc_verts[4] > 0.95 && dv_compat.acc_verts[5] > 0.95 && dv_compat.acc_verts[6] > 0.95);
}

#[test]
fn gpu_svg_gradient_opacity_spread_and_large_coords() {
    let mut cx = make_cx();

    // 1. Lazy gradient upload + 260-wide RGBA32F row + opacity multiplication (fill-opacity * group opacity).
    let svg_opacity = r##"<svg viewBox="0 0 100 100">
        <defs>
            <linearGradient id="unused1"><stop offset="0" stop-color="#fff"/><stop offset="1" stop-color="#000"/></linearGradient>
            <linearGradient id="unused2"><stop offset="0" stop-color="#f00"/><stop offset="1" stop-color="#0f0"/></linearGradient>
            <linearGradient id="used" x1="0" y1="0" x2="1" y2="0">
                <stop offset="0" stop-color="#ff0000"/>
                <stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
        </defs>
        <g opacity="0.5">
            <rect x="0" y="0" width="100" height="100" fill="url(#used)" fill-opacity="0.5"/>
        </g>
    </svg>"##;
    let mut dv = new_draw_vector(&mut cx);
    let doc = parse_svg_with(svg_opacity, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv, &doc, 0.0, 0.0, 100.0, 100.0, 0.0);
    assert_eq!(dv.gradient_row_count, 1, "only the referenced gradient is uploaded (not unused defs)");
    assert_eq!(
        dv.gradient_texture_data.len(),
        GRADIENT_TEX_WIDTH * 4,
        "gradient row width is compact 260 texels (256 ramp + 4 RGBA32F metadata)"
    );
    let mid = eval_gpu_gradient_row(&dv.gradient_texture_data, 0, [50.0, 50.0]);
    assert!((mid[3] - 0.25).abs() < 0.02, "fill-opacity(0.5) * group opacity(0.5) == 0.25, got {:?}", mid);
    assert!((mid[0] - 0.125).abs() < 0.02 && (mid[2] - 0.125).abs() < 0.02, "premultiplied midpoint RGB: {:?}", mid);

    // 2. SpreadMethod (Pad / Repeat / Reflect) + Large coordinates > 65,504 (no f16 Inf/NaN!).
    let svg_spread = r##"<svg viewBox="100000 0 200 100">
        <defs>
            <linearGradient id="g_pad" gradientUnits="userSpaceOnUse" x1="100040" y1="0" x2="100080" y2="0" spreadMethod="pad">
                <stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
            <linearGradient id="g_rep" gradientUnits="userSpaceOnUse" x1="100040" y1="0" x2="100080" y2="0" spreadMethod="repeat">
                <stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
            <linearGradient id="g_ref" gradientUnits="userSpaceOnUse" x1="100040" y1="0" x2="100080" y2="0" spreadMethod="reflect">
                <stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
        </defs>
        <rect x="100000" y="0" width="200" height="30" fill="url(#g_pad)"/>
        <rect x="100000" y="35" width="200" height="30" fill="url(#g_rep)"/>
        <rect x="100000" y="70" width="200" height="30" fill="url(#g_ref)"/>
    </svg>"##;
    let mut dv_sp = new_draw_vector(&mut cx);
    let doc_sp = parse_svg_with(svg_spread, &SvgParseOptions::web()).unwrap();
    // Render with identity transform (no viewBox shift) so content coords stay at x ~ 100,000!
    let mut doc_large = doc_sp.clone();
    doc_large.viewbox = None;
    render_svg(&mut dv_sp, &doc_large, 0.0, 0.0, 200.0, 100.0, 0.0);
    assert_eq!(dv_sp.gradient_row_count, 3);

    // Packed GPU vertices must NEVER contain Inf or NaN even at x = 100,000 (> f16 max 65,504).
    let packed = pack_vector_vertices(&dv_sp.acc_verts);
    for rec in packed.chunks_exact(VECTOR_PACKED_FLOATS_PER_VERTEX) {
        assert!(rec[0].is_finite() && rec[1].is_finite());
        let (p1, p2) = unpack_pair_f16(rec[7]);
        let (p3, cr) = unpack_pair_f16(rec[8]);
        assert!(
            p1.is_finite() && p2.is_finite() && p3.is_finite() && cr.is_finite() && rec[9].is_finite() && rec[10].is_finite(),
            "packed vertex must stay finite at x=100000: p1={p1} p2={p2} p3={p3} cr={cr}"
        );
    }

    // Check Pad / Repeat / Reflect at x = 100020 (t = -0.5) and x = 100100 (t = +1.5) and x = 100120 (t = +2.0).
    let pad_lo = eval_gpu_gradient_row(&dv_sp.gradient_texture_data, 0, [100020.0, 10.0]);
    let pad_hi = eval_gpu_gradient_row(&dv_sp.gradient_texture_data, 0, [100100.0, 10.0]);
    assert!(pad_lo[0] > 0.98 && pad_lo[2] < 0.02, "Pad clamps t=-0.5 to red: {:?}", pad_lo);
    assert!(pad_hi[2] > 0.98 && pad_hi[0] < 0.02, "Pad clamps t=1.5 to blue: {:?}", pad_hi);

    let rep_lo = eval_gpu_gradient_row(&dv_sp.gradient_texture_data, 1, [100020.0, 50.0]);
    let rep_hi = eval_gpu_gradient_row(&dv_sp.gradient_texture_data, 1, [100100.0, 50.0]);
    assert!((rep_lo[0] - 0.5).abs() < 0.02 && (rep_lo[2] - 0.5).abs() < 0.02, "Repeat t=-0.5 -> 0.5: {:?}", rep_lo);
    assert!((rep_hi[0] - 0.5).abs() < 0.02 && (rep_hi[2] - 0.5).abs() < 0.02, "Repeat t=1.5 -> 0.5: {:?}", rep_hi);

    let ref_q = eval_gpu_gradient_row(&dv_sp.gradient_texture_data, 2, [100090.0, 80.0]); // t = 1.25 -> reflect 0.75
    let ref_2 = eval_gpu_gradient_row(&dv_sp.gradient_texture_data, 2, [100120.0, 80.0]); // t = 2.0 -> reflect 0.0 (red)
    assert!((ref_q[0] - 0.25).abs() < 0.02 && (ref_q[2] - 0.75).abs() < 0.02, "Reflect t=1.25 -> 0.75: {:?}", ref_q);
    assert!(ref_2[0] > 0.98 && ref_2[2] < 0.02, "Reflect t=2.0 -> red: {:?}", ref_2);

    // 3. OBB `M_bbox * M_gradTransform` order AND elliptical OBB radial gradient with off-center focal (fx, fy).
    let svg_obb = r##"<svg viewBox="0 0 220 260">
        <defs>
            <linearGradient id="obb_rot" x1="0" y1="0" x2="1" y2="0" gradientTransform="rotate(90, 0.5, 0.5)">
                <stop offset="0" stop-color="#ff0000"/><stop offset="1" stop-color="#0000ff"/>
            </linearGradient>
            <radialGradient id="obb_rad" cx="0.5" cy="0.5" r="0.5" fx="0.75" fy="0.5">
                <stop offset="0" stop-color="#ffffff"/><stop offset="1" stop-color="#000000"/>
            </radialGradient>
        </defs>
        <rect x="10" y="20" width="200" height="100" fill="url(#obb_rot)"/>
        <rect x="10" y="140" width="200" height="100" fill="url(#obb_rad)"/>
    </svg>"##;
    let mut dv_obb = new_draw_vector(&mut cx);
    let doc_obb = parse_svg_with(svg_obb, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_obb, &doc_obb, 0.0, 0.0, 220.0, 260.0, 0.0);
    assert_eq!(dv_obb.gradient_row_count, 2);

    // Linear OBB rotated 90deg around (0.5, 0.5) maps (0.5, 0) -> (110, 20) [t=0, red] and (0.5, 1) -> (110, 120) [t=1, blue].
    let top = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 0, [110.0, 20.0]);
    let bot = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 0, [110.0, 120.0]);
    let left_mid = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 0, [10.0, 70.0]);
    let right_mid = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 0, [210.0, 70.0]);
    assert!(top[0] > 0.98 && top[2] < 0.02, "OBB rotated top should be red: {:?}", top);
    assert!(bot[2] > 0.98 && bot[0] < 0.02, "OBB rotated bottom should be blue: {:?}", bot);
    assert!((left_mid[0] - 0.5).abs() < 0.02 && (right_mid[0] - 0.5).abs() < 0.02, "isolines stay horizontal across 200x100 box");

    // Elliptical OBB radial on rect (10, 140, 200x100): center=(110,190), focal=(160,190), rx=100, ry=50.
    let at_focal = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 1, [160.0, 190.0]);
    let at_top_edge = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 1, [110.0, 140.0]);
    let at_right_edge = eval_gpu_gradient_row(&dv_obb.gradient_texture_data, 1, [210.0, 190.0]);
    assert!(at_focal[0] > 0.98 && at_focal[1] > 0.98, "radial focal point evaluates to t=0 (white): {:?}", at_focal);
    assert!(at_top_edge[0] < 0.02 && at_top_edge[3] > 0.98, "elliptical top edge ry=50 evaluates to t=1 (black): {:?}", at_top_edge);
    assert!(at_right_edge[0] < 0.02 && at_right_edge[3] > 0.98, "elliptical right edge rx=100 evaluates to t=1 (black): {:?}", at_right_edge);

    // 4. End-to-end DrawSvg::draw_abs upload verification in a live Cx frame.
    let mut draw_svg = cx.with_vm(|vm| DrawSvg::script_new_with_default(vm));
    draw_svg.load_from_str_web(svg_obb);
    let pass = DrawPass::new(&mut cx);
    let mut list = DrawList2d::new(&mut cx);
    {
        let event = DrawEvent::default();
        let mut draw = CxDraw::new(&mut cx, &event);
        let mut cx2d = Cx2d::new(&mut draw);
        cx2d.begin_pass(&pass, None);
        list.begin_always(&mut cx2d);
        cx2d.begin_root_turtle(dvec2(220.0, 260.0), Layout::flow_down());
        draw_svg.draw_abs(&mut cx2d, Rect { pos: dvec2(0.0, 0.0), size: dvec2(220.0, 260.0) });
        cx2d.end_pass_sized_turtle();
        list.end(&mut cx2d);
        cx2d.end_pass(&pass);
    }
    assert!(draw_svg.draw_super.gradient_texture.is_some(), "DrawSvg uploaded gradient texture");
    assert_eq!(draw_svg.draw_super.gradient_row_count, 2);
}

#[test]
fn gpu_svg_cyclic_use_terminates_cleanly() {
    let mut cx = make_cx();

    // 1. Direct self-cycle in <symbol>.
    let self_cycle = r##"<svg viewBox="0 0 100 100">
        <defs><symbol id="a"><use href="#a"/></symbol></defs>
        <use href="#a"/>
    </svg>"##;
    let mut dv = new_draw_vector(&mut cx);
    let mut budget = SvgBudget::default();
    let doc = parse_svg_with(self_cycle, &SvgParseOptions::web()).unwrap();
    render_svg_with_budget(&mut dv, &doc, 0.0, 0.0, 100.0, 100.0, 0.0, &mut budget);
    assert!(budget.active_ids.is_empty(), "cycle unwound cleanly with empty active stack");
    assert!(budget.visited_nodes < 100);

    // 2. Mutual cycle across arbitrary <g> definitions.
    let mutual_cycle = r##"<svg viewBox="0 0 100 100">
        <defs>
            <g id="a"><use href="#b"/></g>
            <g id="b"><use href="#a"/></g>
        </defs>
        <use href="#a"/>
    </svg>"##;
    let mut dv_m = new_draw_vector(&mut cx);
    let mut budget_m = SvgBudget::default();
    let doc_m = parse_svg_with(mutual_cycle, &SvgParseOptions::web()).unwrap();
    render_svg_with_budget(&mut dv_m, &doc_m, 0.0, 0.0, 100.0, 100.0, 0.0, &mut budget_m);
    assert!(budget_m.active_ids.is_empty());
    assert!(budget_m.visited_nodes < 100);

    // 3. Billion Laughs exponential <use> amplification capped strictly by SvgBudget.
    let mut bl = String::from(r##"<svg viewBox="0 0 100 100"><defs><rect id="u0" width="2" height="2"/>"##);
    for level in 1..=8 {
        bl.push_str(&format!(r##"<g id="u{level}">"##));
        for _ in 0..10 {
            bl.push_str(&format!(r##"<use href="#u{}"/>"##, level - 1));
        }
        bl.push_str("</g>");
    }
    bl.push_str(r##"</defs><use href="#u8"/></svg>"##);
    let mut dv_bl = new_draw_vector(&mut cx);
    let mut tight_budget = SvgBudget {
        max_depth: 32,
        max_nodes: 256,
        ..SvgBudget::default()
    };
    let doc_bl = parse_svg_with(&bl, &SvgParseOptions::web()).unwrap();
    render_svg_with_budget(&mut dv_bl, &doc_bl, 0.0, 0.0, 100.0, 100.0, 0.0, &mut tight_budget);
    assert!(
        tight_budget.visited_nodes <= 256,
        "Billion Laughs stopped strictly within node budget: {}",
        tight_budget.visited_nodes
    );
    assert!(tight_budget.active_ids.is_empty());

    // 4. <defs> nested inside <g> + <use> targeting arbitrary <rect id="r"/> with style inheritance.
    let nested_defs_use = r##"<svg viewBox="0 0 100 100">
        <g><defs><rect id="tile" x="10" y="10" width="20" height="20"/></defs></g>
        <use href="#tile" x="30" y="0" fill="#00ff00"/>
    </svg>"##;
    let mut dv_u = new_draw_vector(&mut cx);
    let doc_u = parse_svg_with(nested_defs_use, &SvgParseOptions::web()).unwrap();
    render_svg(&mut dv_u, &doc_u, 0.0, 0.0, 100.0, 100.0, 0.0);
    assert!(mesh_covers_point(&dv_u, 50.0, 20.0), "<use> renders nested-defs rect shifted by x=30");
    assert!(
        dv_u.acc_verts[4] < 0.05 && dv_u.acc_verts[5] > 0.95 && dv_u.acc_verts[6] < 0.05,
        "<use fill=\"#00ff00\"> inherited green fill into referenced shape"
    );

    // 5. Pre-parsed SMIL path morph animation (PreparedPathAnim).
    let morph_svg = r##"<svg viewBox="0 0 100 100">
        <path d="M 0 0 L 20 0 L 20 20 L 0 20 Z" fill="#ff0000">
            <animate attributeName="d" from="M 0 0 L 20 0 L 20 20 L 0 20 Z" to="M 40 40 L 80 40 L 80 80 L 40 80 Z" dur="2s"/>
        </path>
    </svg>"##;
    let doc_morph = parse_svg_with(morph_svg, &SvgParseOptions::web()).unwrap();
    assert!(!doc_morph.nodes[0].prepared_path_anims.is_empty(), "path morph keyframes pre-parsed at load time");
    let mut dv_morph = new_draw_vector(&mut cx);
    render_svg(&mut dv_morph, &doc_morph, 0.0, 0.0, 100.0, 100.0, 1.0);
    // At t=1.0 (progress 0.5), rect is interpolated to [20..50, 20..50].
    assert!(mesh_covers_point(&dv_morph, 35.0, 35.0), "morphed path covers midpoint [20..50]");
    assert!(!mesh_covers_point(&dv_morph, 5.0, 5.0), "morphed path moved away from initial [0..20]");
}

struct TestSvgHandleGc;
impl ScriptHandleGc for TestSvgHandleGc {
    fn gc(&mut self) {}
}

fn register_in_memory_svg_resource(cx: &mut Cx, name: &str, svg: &str) -> ScriptHandleRef {
    let (heap_key, handle_ref) = cx.with_vm(|vm| {
        let htype = vm.new_handle_type(id_lut!(test_svg_res));
        let handle = vm.bx.heap.new_handle(htype, Box::new(TestSvgHandleGc));
        let href = vm.bx.heap.new_handle_ref(handle);
        (href.heap_key(), href)
    });
    cx.script_data.resources.resources.borrow_mut().push(CxScriptResource {
        abs_path: format!("mem://{name}"),
        dependency_path: None,
        web_url: None,
        data: CxScriptResourceData::Loaded(Rc::new(svg.as_bytes().to_vec())),
        handles: vec![(heap_key, handle_ref.as_handle())],
    });
    handle_ref
}

#[test]
fn draw_svg_glyph_reloads_on_handle_change_and_respects_budget() {
    let mut cx = make_cx();

    let svg_a = r##"<svg viewBox="0 0 10 10"><rect x="0" y="0" width="10" height="10" fill="#ff0000"/></svg>"##;
    let svg_b = r##"<svg viewBox="0 0 40 20">
        <rect x="0" y="0" width="40" height="20" rx="6" ry="2" fill="#00ff00"/>
        <line x1="2" y1="10" x2="38" y2="10" stroke="#0000ff" stroke-width="2"/>
    </svg>"##;
    let handle_a = register_in_memory_svg_resource(&mut cx, "a.svg", svg_a);
    let handle_b = register_in_memory_svg_resource(&mut cx, "b.svg", svg_b);

    let mut glyph = cx.with_vm(|vm| DrawSvgGlyph::script_new_with_default(vm));
    glyph.svg = Some(handle_a);
    glyph.load_svg(&mut cx);
    glyph.rebuild_cache();
    assert!((glyph.content_size.x - 10.0).abs() < 1e-3 && (glyph.content_size.y - 10.0).abs() < 1e-3);
    let shape_a = glyph.cached_shape.expect("SVG A produced a cached GlyphShape");
    assert_eq!(glyph.draw_super.shape(shape_a).unwrap().layers.len(), 1);

    // Swapping `glyph.svg` to a different resource handle MUST trigger reload & cache invalidation.
    glyph.svg = Some(handle_b);
    glyph.load_svg(&mut cx);
    assert!(!glyph.cache_valid, "handle swap invalidates cached glyph shape");
    assert!((glyph.content_size.x - 40.0).abs() < 1e-3 && (glyph.content_size.y - 20.0).abs() < 1e-3);
    glyph.rebuild_cache();
    let shape_b = glyph.cached_shape.expect("SVG B produced a reloaded GlyphShape");
    assert_eq!(
        glyph.draw_super.shape(shape_b).unwrap().layers.len(),
        2,
        "SVG B emits both rect fill layer and line stroke layer"
    );

    // Cyclic <use> + Billion Laughs inside DrawSvgGlyph MUST terminate cleanly within SvgBudget.
    let cyclic_svg = r##"<svg viewBox="0 0 100 100">
        <defs><symbol id="loop"><use href="#loop"/></symbol></defs>
        <use href="#loop"/>
        <rect x="5" y="5" width="10" height="10" fill="#fff"/>
    </svg>"##;
    glyph.load_from_str(cyclic_svg);
    let mut budget = SvgBudget { max_depth: 16, max_nodes: 128, ..SvgBudget::default() };
    glyph.rebuild_cache_with_budget(&mut budget);
    assert!(budget.active_ids.is_empty());
    assert!(budget.visited_nodes <= 128);
    assert!(glyph.cached_shape.is_some(), "non-cyclic sibling shape still rendered");
}
