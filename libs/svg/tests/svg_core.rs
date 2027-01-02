#![forbid(unsafe_code)]
//! Conformance, security, and regression tests for the unified `makepad-svg` Core (Slices 1 & 2).

use makepad_svg::animate::{
    eval_float_animation, eval_prepared_path_animation, eval_transform_animation, PreparedPathAnim,
};
use makepad_svg::color::{parse_color, parse_color_with_current, parse_css_color, CssColor};
use makepad_svg::document::*;
use makepad_svg::filter::{parse_filter_list, LightSource, PrimKind, TurbulenceType};
use makepad_svg::geometry::{
    apply_spread, dash_subpaths, eval_radial_t, expand_stroke_outline, point_in_subpaths,
    rect_to_path, signed_area, Polyline,
};
use makepad_svg::parse::{parse_svg, parse_svg_with, SvgParseOptions};
use makepad_svg::path::{FillRule, LineCap, LineJoin, PathCmd, VectorPath};
use makepad_svg::path_data::parse_path_data;
use makepad_svg::resolve::{
    apply_svg_view_fragment, hit_test_clip_path, instantiate_use, node_local_bbox, node_stroke_bbox,
    svg_intrinsic_size, walk_expanded_scene, BboxCache, SvgBudget,
};
use makepad_svg::tessellate::{compute_clip_radii, Tessellator, VVertex};
use makepad_svg::transform::parse_transform;
use makepad_svg::values::{
    parse_clip_path_spec, parse_len, parse_paint_spec, parse_preserve_aspect_ratio,
    parse_svg_view_fragment, parse_url_ref, PreserveAspectRatio, SpreadMethod,
};
use makepad_svg::xml::{decode_entities, parse_xml, parse_xml_arena, MAX_XML_DEPTH};

fn tri_covers(verts: &[VVertex], indices: &[u32], p: [f32; 2]) -> bool {
    let side = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| {
        (f64::from(a[0]) - f64::from(c[0])) * (f64::from(b[1]) - f64::from(c[1]))
            - (f64::from(b[0]) - f64::from(c[0])) * (f64::from(a[1]) - f64::from(c[1]))
    };
    indices.chunks_exact(3).any(|tri| {
        let q = |k: u32| [verts[k as usize].x, verts[k as usize].y];
        let (a, b, c) = (q(tri[0]), q(tri[1]), q(tri[2]));
        let (d1, d2, d3) = (side(p, a, b), side(p, b, c), side(p, c, a));
        !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
    })
}

// ---- 11 Required Named Tests ----

#[test]
fn xml_eof_close_tag_does_not_panic() {
    for malformed in [
        "<svg></",
        "<svg></>",
        "<svg></s",
        "<svg><g></",
        "<svg><![CDATA[unterminated",
        "<svg><!-- unterminated",
        "<svg><?pi unterminated",
        "<svg><!DOCTYPE svg [<!ENTITY a 'b'",
        "<svg><rect x=\"1",
        "<svg><rect x='1",
        "<svg><",
        "</",
    ] {
        let _ = parse_xml(malformed);
        let _ = parse_xml_arena(malformed, 1024);
        let _ = parse_svg(malformed);
        let _ = parse_svg_with(malformed, &SvgParseOptions::web());
    }
    // Entities & CDATA & depth/node caps
    assert_eq!(decode_entities("&amp;&lt;&gt;&quot;&apos;&#65;&#x42;&#0;"), "&<>\"'AB&#0;");
    let el = parse_xml("<svg:svg xmlns:svg=\"http://www.w3.org/2000/svg\"><svg:text><![CDATA[a < b]]></svg:text></svg:svg>").unwrap();
    assert_eq!(el.tag, "svg");
    assert_eq!(el.children[0].text, "a < b");

    // Depth cap in parse_xml
    let deep = format!("<svg>{}<rect/>{}</svg>", "<g>".repeat(200), "</g>".repeat(200));
    let tree = parse_xml(&deep).unwrap();
    let mut d = 0usize;
    let mut cur = &tree;
    while let Some(c) = cur.children.first() {
        d += 1;
        cur = c;
    }
    assert!(d <= MAX_XML_DEPTH);
}

#[test]
fn multibyte_utf8_values_never_panic() {
    // Every single UTF-8 char-boundary panic case from the security audit:
    assert_eq!(parse_len("€€€"), None);
    assert_eq!(parse_len("calc(€€€)"), None);
    assert_eq!(parse_preserve_aspect_ratio("€€ab"), PreserveAspectRatio::default());
    assert_eq!(parse_color("€€€€"), None);
    assert_eq!(parse_color_with_current("€€€€", (0.0, 0.0, 0.0, 1.0)), None);
    assert_eq!(parse_url_ref("€€"), None);
    assert_eq!(parse_paint_spec("€€"), None);
    assert_eq!(parse_clip_path_spec("circle(€€€ at €€€)"), None);
    assert_eq!(parse_svg_view_fragment("€€€€€€€€"), None);
    assert!(parse_filter_list("drop-shadow(€€€€ 1px 1px)", (0.0, 0.0, 0.0, 1.0)).is_empty());

    let svg = r#"<svg preserveAspectRatio="€€ab" width="€€€" height="€€"><rect fill="€€€€" stroke="€€" clip-path="€€€"/></svg>"#;
    let doc = parse_svg_with(svg, &SvgParseOptions::web()).expect("parses without panic");
    assert_eq!(doc.nodes.len(), 1);
}

#[test]
fn css_selector_combinators_and_specificity() {
    let svg = r##"
    <svg viewBox="0 0 100 100">
      <style>
        .hidden rect { fill: blue; }
        #hero { fill: green; }
        rect { fill: red; }
        .a.b { stroke: #00ff00; }
        g > rect[data-k="direct"] { fill: yellow; }
        circle + rect { fill: purple; }
        line ~ rect { stroke: orange; }
        rect.imp { fill: cyan !important; }
      </style>
      <rect id="plain" width="10" height="10"/>
      <rect id="hero" class="a b" width="10" height="10"/>
      <g class="hidden"><rect id="in-hidden" width="10" height="10"/></g>
      <g><rect id="child" data-k="direct" width="10" height="10"/></g>
      <g><circle r="1"/><rect id="adj" width="10" height="10"/></g>
      <g><line x2="1"/><circle r="1"/><rect id="gen" width="10" height="10"/></g>
      <rect id="imp" class="imp" style="fill: black" width="10" height="10"/>
    </svg>
    "##;
    let doc = parse_svg_with(svg, &SvgParseOptions::web()).unwrap();
    let find_fill = |id: &str| -> (f32, f32, f32, f32) {
        let mut stack: Vec<&SvgSceneNode> = doc.nodes.iter().collect();
        while let Some(n) = stack.pop() {
            if n.id.as_deref() == Some(id) {
                match n.style.fill {
                    Some(SvgPaint::Color(r, g, b, a)) => return (r, g, b, a),
                    ref other => panic!("unexpected fill on {id}: {other:?}"),
                }
            }
            if let SvgSceneKind::Group(kids) = &n.kind {
                stack.extend(kids.iter());
            }
        }
        panic!("node {id} not found");
    };

    // Plain rect must NOT match `.hidden rect` -> gets `rect { fill: red }`
    let plain = find_fill("plain");
    assert!((plain.0 - 1.0).abs() < 1e-4 && plain.1.abs() < 1e-4 && plain.2.abs() < 1e-4, "plain={plain:?}");

    // `#hero` (1,0,0) beats later `rect` (0,0,1) -> green (0, 128/255, 0)
    let hero = find_fill("hero");
    assert!(hero.0.abs() < 1e-4 && hero.1 > 0.4 && hero.2.abs() < 1e-4, "hero={hero:?}");

    // `.hidden rect` (0,1,1) beats `rect` (0,0,1) -> blue
    let in_hidden = find_fill("in-hidden");
    assert!(in_hidden.0.abs() < 1e-4 && in_hidden.1.abs() < 1e-4 && (in_hidden.2 - 1.0).abs() < 1e-4, "in_hidden={in_hidden:?}");

    // `g > rect[data-k="direct"]` -> yellow
    let child = find_fill("child");
    assert!((child.0 - 1.0).abs() < 1e-4 && (child.1 - 1.0).abs() < 1e-4 && child.2.abs() < 1e-4, "child={child:?}");

    // `circle + rect` -> purple
    let adj = find_fill("adj");
    assert!(adj.0 > 0.4 && adj.1.abs() < 1e-4 && adj.2 > 0.4, "adj={adj:?}");

    // `rect.imp { fill: cyan !important }` beats inline `style="fill: black"`
    let imp = find_fill("imp");
    assert!(imp.0.abs() < 1e-4 && (imp.1 - 1.0).abs() < 1e-4 && (imp.2 - 1.0).abs() < 1e-4, "imp={imp:?}");

    // Verify `line ~ rect` matched `#gen` stroke = orange
    let gen_node = doc.defs.nodes_by_id.get("gen").unwrap();
    assert!(matches!(gen_node.scene.style.stroke, Some(SvgPaint::Color(r, g, b, _)) if r > 0.9 && g > 0.5 && b < 0.1));
}

#[test]
fn path_smooth_cubic_and_quad_control_reset() {
    // Q followed by S: S must NOT reflect Q's control point; its first cubic ctrl == current point (20, 0).
    let mut p1 = VectorPath::new();
    parse_path_data("M 0 0 Q 10 20 20 0 S 30 10 40 0", &mut p1);
    let cubics: Vec<_> = p1.cmds.iter().filter_map(|c| match *c {
        PathCmd::BezierTo(x1, y1, x2, y2, x, y) => Some((x1, y1, x2, y2, x, y)),
        _ => None,
    }).collect();
    assert_eq!(cubics.len(), 2);
    // Second curve is S: first ctrl must be (20, 0), NOT reflected (30, -20)!
    assert!((cubics[1].0 - 20.0).abs() < 1e-4 && (cubics[1].1 - 0.0).abs() < 1e-4, "S after Q: {:?}", cubics[1]);

    // C followed by T: T must NOT reflect C's control point; quad ctrl == current point (30, 0),
    // so cubic conversion has c1 = (30, 0), c2 = 30 + 2/3*(50-30)? No: q=(30,0), start=(30,0), end=(50,0) -> c1=(30,0), c2=(36.6667, 0).
    let mut p2 = VectorPath::new();
    parse_path_data("M 0 0 C 10 20 20 20 30 0 T 50 0", &mut p2);
    let cubics2: Vec<_> = p2.cmds.iter().filter_map(|c| match *c {
        PathCmd::BezierTo(x1, y1, x2, y2, x, y) => Some((x1, y1, x2, y2, x, y)),
        _ => None,
    }).collect();
    assert_eq!(cubics2.len(), 2);
    // If T had wrongly reflected (20, 20) to (40, -20), y1 and y2 would be negative (~ -13.33).
    assert!(cubics2[1].1.abs() < 1e-4 && cubics2[1].3.abs() < 1e-4, "T after C must reset ctrl: {:?}", cubics2[1]);

    // Strict stop-on-first-error + exponent rollback + reject non-finite (1e999)
    let mut p3 = VectorPath::new();
    parse_path_data("M 0 0 L 10 0 ? L 99 99", &mut p3);
    assert_eq!(p3.cmds, vec![PathCmd::MoveTo(0.0, 0.0), PathCmd::LineTo(10.0, 0.0)]);

    let mut p4 = VectorPath::new();
    parse_path_data("M 0 0 L 10 1e+ L 99 99", &mut p4);
    assert_eq!(p4.cmds, vec![PathCmd::MoveTo(0.0, 0.0), PathCmd::LineTo(10.0, 1.0)]);

    let mut p5 = VectorPath::new();
    parse_path_data("M 0 0 L 1e999 0 L 5 5", &mut p5);
    assert_eq!(p5.cmds, vec![PathCmd::MoveTo(0.0, 0.0)]);
}

#[test]
fn use_cycle_and_billion_laughs_stay_within_budget() {
    // 1. Direct & mutual <use> cycles
    let cyclic = r##"
    <svg viewBox="0 0 100 100">
      <defs>
        <symbol id="a"><use href="#b"/><rect width="5" height="5"/></symbol>
        <symbol id="b"><use href="#a"/></symbol>
      </defs>
      <use href="#a"/>
    </svg>
    "##;
    let doc = parse_svg_with(cyclic, &SvgParseOptions::web()).unwrap();
    let mut budget = SvgBudget::default();
    let mut leaves = 0usize;
    walk_expanded_scene(&doc, &doc.nodes, &Transform2d::identity(), (100.0, 100.0), &mut budget, &mut |_, _| {
        leaves += 1;
    });
    assert!(leaves >= 1);
    assert!(budget.visited_nodes <= budget.max_nodes);
    assert!(budget.active_ids.is_empty());
    let _ = doc.compute_bounds();

    // 2. Billion Laughs (10^10 theoretical expansion in < 1.5 KB)
    let mut bl = String::from("<svg viewBox=\"0 0 100 100\"><defs><rect id=\"g0\" width=\"1\" height=\"1\"/>");
    for level in 1..=10 {
        bl.push_str(&format!("<g id=\"g{level}\">"));
        for _ in 0..10 {
            bl.push_str(&format!("<use href=\"#g{}\"/>", level - 1));
        }
        bl.push_str("</g>");
    }
    bl.push_str("</defs><use href=\"#g10\"/></svg>");
    let bl_doc = parse_svg_with(&bl, &SvgParseOptions::web()).unwrap();
    let mut bl_budget = SvgBudget { max_depth: 32, max_nodes: 2048, ..SvgBudget::default() };
    walk_expanded_scene(&bl_doc, &bl_doc.nodes, &Transform2d::identity(), (100.0, 100.0), &mut bl_budget, &mut |_, _| {});
    assert_eq!(bl_budget.visited_nodes, bl_budget.max_nodes, "Billion Laughs halted cleanly at budget cap");
    assert!(bl_budget.active_ids.is_empty());

    // 3. Verify <use> style inheritance (fill="green" passes into unresolved shape in <defs>)
    let inherit_svg = r##"
    <svg viewBox="0 0 20 20">
      <defs><rect id="box" width="10" height="10"/></defs>
      <use href="#box" fill="lime"/>
    </svg>
    "##;
    let idoc = parse_svg_with(inherit_svg, &SvgParseOptions::web()).unwrap();
    let use_node = &idoc.nodes[0];
    let mut ibudget = SvgBudget::default();
    let inst = instantiate_use(&idoc, "box", &use_node.style, (20.0, 20.0), &mut ibudget).unwrap();
    assert_eq!(inst.len(), 1);
    assert!(matches!(inst[0].style.fill, Some(SvgPaint::Color(r, g, b, _)) if r == 0.0 && g == 1.0 && b == 0.0));
}

#[test]
fn radial_gradient_focal_point_exact() {
    let c = [0.0, 0.0];
    let f = [5.0, 0.0];
    let r = 10.0;

    // p == f => t == 0.0
    let t_focal = eval_radial_t(f, c, f, r, 0.0).unwrap();
    assert!((t_focal - 0.0).abs() < 1e-5, "at focal point: {t_focal}");

    // |p - c| == r => t == 1.0 on all sides
    for p in [[10.0, 0.0], [-10.0, 0.0], [0.0, 10.0], [0.0, -10.0]] {
        let t = eval_radial_t(p, c, f, r, 0.0).unwrap();
        assert!((t - 1.0).abs() < 1e-4, "on outer circle {p:?}: {t}");
    }

    // Halfway along +x from focal (5,0) to outer (10,0) => t == 0.5
    let t_mid = eval_radial_t([7.5, 0.0], c, f, r, 0.0).unwrap();
    assert!((t_mid - 0.5).abs() < 1e-4, "halfway: {t_mid}");

    // Focal outside outer circle is clamped inside 0.999 * r
    let t_clamped = eval_radial_t([9.99, 0.0], c, [25.0, 0.0], r, 0.0).unwrap();
    assert!(t_clamped.abs() < 1e-3, "clamped focal: {t_clamped}");
    let t_outer = eval_radial_t([10.0, 0.0], c, [25.0, 0.0], r, 0.0).unwrap();
    assert!((t_outer - 1.0).abs() < 1e-3, "clamped outer: {t_outer}");

    // SVG 2 non-zero focal radius fr = 2.0, r = 10.0
    let t_fr = eval_radial_t([6.0, 0.0], c, c, 10.0, 2.0).unwrap();
    assert!((t_fr - 0.5).abs() < 1e-4, "with fr=2: {t_fr}");

    // Spread modes
    assert!((apply_spread(1.3, SpreadMethod::Repeat) - 0.3).abs() < 1e-5);
    assert!((apply_spread(1.3, SpreadMethod::Reflect) - 0.7).abs() < 1e-5);
    assert_eq!(apply_spread(1.3, SpreadMethod::Pad), 1.0);
}

#[test]
fn sweep_tessellator_never_panics_on_nan_inf_or_slivers() {
    let mut tess = Tessellator::default();
    let (mut verts, mut indices) = (Vec::new(), Vec::new());

    // 1. NaN / Inf / -0.0 path
    let mut bad = VectorPath::new();
    bad.set_fill_rule(FillRule::NonZero);
    bad.move_to(f32::NAN, 0.0);
    bad.line_to(f32::INFINITY, f32::NEG_INFINITY);
    bad.move_to(-0.0, -0.0);
    bad.line_to(10.0, 0.0);
    bad.line_to(10.0, 10.0);
    bad.line_to(f32::NAN, 10.0);
    bad.close();
    tess.flatten(&bad, 0.25);
    tess.fill(1.0, LineJoin::Miter, 4.0, false, &mut verts, &mut indices);
    assert!(indices.iter().all(|&i| (i as usize) < verts.len()));
    tess.stroke(2.0, LineCap::Round, LineJoin::Round, 4.0, 1.0, &mut verts, &mut indices);
    assert!(indices.iter().all(|&i| (i as usize) < verts.len()));

    // 2. Degenerate bowtie + zero-area collinear slivers + huge coordinates
    let mut sliver = VectorPath::new();
    sliver.move_to(0.0, 0.0);
    sliver.line_to(10.0, 10.0);
    sliver.line_to(10.0, 0.0);
    sliver.line_to(0.0, 10.0);
    sliver.close();
    // Collinear needle
    sliver.move_to(0.0, 0.0);
    sliver.line_to(5.0, 5.0);
    sliver.line_to(10.0, 10.0);
    sliver.line_to(5.0, 5.0);
    sliver.close();
    // Huge coordinates that would overflow f32 cross products
    sliver.move_to(1e24, 0.0);
    sliver.line_to(1e24 + 1e20, 1e20);
    sliver.line_to(1e24, 1e20);
    sliver.close();
    tess.flatten(&sliver, 0.25);
    tess.fill(0.5, LineJoin::Bevel, 4.0, false, &mut verts, &mut indices);
    compute_clip_radii(&mut verts, &indices);
    assert!(indices.iter().all(|&i| (i as usize) < verts.len()));

    // 3. Large 1000-stripe polygon (2000+ active edges at once) stays fast and panic-free
    let mut stripes = VectorPath::new();
    stripes.set_fill_rule(FillRule::EvenOdd);
    for k in 0..500 {
        let y0 = (k * 4) as f32;
        stripes.rect(0.0, y0, 100.0, 2.0);
    }
    tess.flatten(&stripes, 0.25);
    tess.fill(0.0, LineJoin::Miter, 4.0, false, &mut verts, &mut indices);
    assert!(!indices.is_empty());
    assert!(indices.iter().all(|&i| (i as usize) < verts.len()));
}

#[test]
fn dash_zero_length_round_cap_produces_dots() {
    let line = vec![Polyline { pts: vec![[0.0, 0.0], [30.0, 0.0]], closed: false }];
    let dashed = dash_subpaths(&line, &[0.0, 10.0], 0.0);
    assert_eq!(dashed.len(), 4, "expected 4 zero-length dots at x=0,10,20,30: {dashed:?}");
    for (i, d) in dashed.iter().enumerate() {
        let x = (i * 10) as f32;
        assert!((d.pts[0][0] - x).abs() < 1e-4 && d.pts[0][1].abs() < 1e-4);
    }

    let round_dots = expand_stroke_outline(&dashed, 2.0, LineCap::Round, LineJoin::Miter, 4.0);
    assert_eq!(round_dots.len(), 4);
    for x in [0.0, 10.0, 20.0, 30.0] {
        assert!(point_in_subpaths(x, 0.0, &round_dots, false), "dot at x={x} should be filled");
    }
    assert!(!point_in_subpaths(5.0, 0.0, &round_dots, false), "gap at x=5 should be empty");

    let square_dots = expand_stroke_outline(&dashed, 2.0, LineCap::Square, LineJoin::Miter, 4.0);
    assert_eq!(square_dots.len(), 4);

    let butt_dots = expand_stroke_outline(&dashed, 2.0, LineCap::Butt, LineJoin::Miter, 4.0);
    assert!(butt_dots.is_empty(), "butt cap on zero-length dash emits nothing");
}

#[test]
fn stroke_join_winding_has_no_holes_for_left_and_right_turns() {
    // S-turn polyline: right turn at (50, 0) -> (50, 50), left turn at (50, 50) -> (100, 50)
    let s_curve = vec![Polyline {
        pts: vec![[0.0, 0.0], [50.0, 0.0], [50.0, 50.0], [100.0, 50.0]],
        closed: false,
    }];
    let hw = 10.0;
    for join in [LineJoin::Bevel, LineJoin::Miter, LineJoin::Round] {
        let polys = expand_stroke_outline(&s_curve, hw, LineCap::Butt, join, 4.0);
        assert!(polys.len() >= 5);
        for (idx, poly) in polys.iter().enumerate() {
            let area = signed_area(&poly.pts);
            assert!(area > 0.0, "polygon {idx} for join {join:?} must have positive winding, got {area}");
        }
        // Sample inside BOTH the first turn's outer region AND the second turn's outer region under NonZero!
        // Turn 1 at (50, 0): incoming +X, outgoing +Y -> outer corner is (+x, -y) side near (53, -3)
        assert!(point_in_subpaths(53.0, -3.0, &polys, false), "hole at first turn for {join:?}");
        // Turn 2 at (50, 50): incoming +Y, outgoing +X -> outer corner is (-x, +y) side near (47, 53)
        assert!(point_in_subpaths(47.0, 53.0, &polys, false), "hole at second turn for {join:?}");
        // And vertex centers themselves must be filled
        assert!(point_in_subpaths(50.0, 0.0, &polys, false));
        assert!(point_in_subpaths(50.0, 50.0, &polys, false));
    }
}

#[test]
fn fill_rule_nonzero_vs_evenodd_on_nested_same_winding_squares() {
    let make_nested = |rule: FillRule| {
        let mut p = VectorPath::new();
        p.set_fill_rule(rule);
        // Both squares have the SAME winding direction
        p.rect(0.0, 0.0, 100.0, 100.0);
        p.rect(25.0, 25.0, 50.0, 50.0);
        p
    };

    let mut tess = Tessellator::default();
    let (mut verts, mut indices) = (Vec::new(), Vec::new());

    // NonZero: inner square has winding 2 != 0 -> center (50, 50) IS filled!
    tess.flatten(&make_nested(FillRule::NonZero), 0.25);
    assert!(tess.uses_nonzero_fill());
    tess.fill(0.0, LineJoin::Miter, 4.0, false, &mut verts, &mut indices);
    assert!(tri_covers(&verts, &indices, [10.0, 50.0]), "NonZero ring filled");
    assert!(tri_covers(&verts, &indices, [50.0, 50.0]), "NonZero center must be filled");

    // EvenOdd: inner square has winding 2 (even) -> center (50, 50) is a HOLE!
    tess.flatten(&make_nested(FillRule::EvenOdd), 0.25);
    assert!(!tess.uses_nonzero_fill());
    tess.fill(0.0, LineJoin::Miter, 4.0, false, &mut verts, &mut indices);
    assert!(tri_covers(&verts, &indices, [10.0, 50.0]), "EvenOdd ring filled");
    assert!(!tri_covers(&verts, &indices, [50.0, 50.0]), "EvenOdd center must be empty hole");
}

#[test]
fn animate_rotate_pivot_matches_static_transform() {
    let static_xf = parse_transform("rotate(90 32 32)");
    let anim = SvgAnimateTransform {
        kind: AnimateTransformType::Rotate,
        from: Some("0 32 32".to_owned()),
        to: Some("180 32 32".to_owned()),
        values: None,
        key_times: None,
        dur: 2.0,
        begin: 0.0,
        repeat_count: RepeatCount::Count(1.0),
        calc_mode: AnimateCalcMode::Linear,
        fill: AnimateFill::Freeze,
    };
    // At t = 1.0 (50% of 0..180 = 90 deg around (32, 32))
    let anim_xf = eval_transform_animation(&anim, 1.0).unwrap();
    for pt in [(32.0, 32.0), (32.0, 21.0), (10.0, 50.0)] {
        let a = static_xf.apply(pt.0, pt.1);
        let b = anim_xf.apply(pt.0, pt.1);
        assert!(
            (a.0 - b.0).abs() < 1e-4 && (a.1 - b.1).abs() < 1e-4,
            "pt={pt:?}: static={a:?} vs animate={b:?}"
        );
    }

    // Discrete calcMode + keySplines + PreparedPathAnim
    let discrete = SvgAnimate {
        attribute: AnimateAttribute::Opacity,
        values: Some(vec!["0".into(), "0.5".into(), "1".into()]),
        dur: 3.0,
        calc_mode: AnimateCalcMode::Discrete,
        ..SvgAnimate::default()
    };
    assert_eq!(eval_float_animation(&discrete, 0.9), Some(0.0));
    assert_eq!(eval_float_animation(&discrete, 1.1), Some(0.5));
    assert_eq!(eval_float_animation(&discrete, 2.5), Some(1.0));

    let spline = SvgAnimate {
        attribute: AnimateAttribute::Opacity,
        values: Some(vec!["0".into(), "1".into()]),
        key_times: Some(vec![0.0, 1.0]),
        key_splines: Some(vec![[0.0, 1.0, 0.0, 1.0]]), // fast ease-out: > 0.5 at t=0.5
        dur: 2.0,
        calc_mode: AnimateCalcMode::Spline,
        ..SvgAnimate::default()
    };
    let v_mid = eval_float_animation(&spline, 1.0).unwrap();
    assert!(v_mid > 0.75, "spline ease-out should be > 0.75 at midpoint, got {v_mid}");

    let morph = SvgAnimate {
        attribute: AnimateAttribute::D,
        from: Some("M 0 0 L 10 0".into()),
        to: Some("M 0 0 L 10 20".into()),
        dur: 2.0,
        ..SvgAnimate::default()
    };
    let prep = PreparedPathAnim::from_animate(&morph).unwrap();
    let mid_path = eval_prepared_path_animation(&prep, &morph, 1.0).unwrap();
    assert_eq!(mid_path.cmds, vec![PathCmd::MoveTo(0.0, 0.0), PathCmd::LineTo(10.0, 10.0)]);
}

// ---- Additional Spec & Architecture Verification Tests ----

#[test]
fn svg2_defs_hoisting_gradients_filters_views_clip_hit_test_and_memo_bbox() {
    // 1. Default fill black in web() vs white in compat parse_svg()
    let minimal = r#"<svg width="200" viewBox="0 0 100 50"><rect width="10" height="10" ry="3"/></svg>"#;
    let web_doc = parse_svg_with(minimal, &SvgParseOptions::web()).unwrap();
    assert_eq!(web_doc.logical_size(), (200.0, 100.0));
    let intr = svg_intrinsic_size(&web_doc);
    assert_eq!(intr.width, Some(200.0));
    assert_eq!(intr.height, None);
    assert_eq!(intr.aspect_ratio, Some(2.0));
    assert!(matches!(web_doc.nodes[0].style.fill, Some(SvgPaint::Color(0.0, 0.0, 0.0, 1.0))));
    if let SvgNode::Rect(r) = &web_doc.root[0] {
        assert_eq!((r.rx, r.ry), (3.0, 3.0), "ry-only rect copies ry to rx");
    } else {
        panic!("expected rect");
    }

    // 2. Defs hoisted from nested <g>, multi-hop gradient href, % coords, fx/fy default to cx/cy
    let svg = r##"
    <svg viewBox="0 0 100 100">
      <g>
        <defs>
          <linearGradient id="base" x1="0%" x2="100%" spreadMethod="reflect">
            <stop offset="0%" stop-color="red"/>
            <stop offset="100%" stop-color="blue" stop-opacity="0.5"/>
          </linearGradient>
          <radialGradient id="mid" href="#base" cx="25%" cy="75%" r="50%"/>
          <radialGradient id="top" href="#mid"/>
          <filter id="f1">
            <feTurbulence type="fractalNoise" baseFrequency="0.05 0.1" numOctaves="3"/>
            <feDiffuseLighting surfaceScale="2.5">
              <fePointLight x="10" y="20" z="30"/>
            </feDiffuseLighting>
          </filter>
          <filter id="just-blur"><feGaussianBlur stdDeviation="4"/></filter>
          <clipPath id="cp">
            <rect x="10" y="10" width="40" height="20" rx="5" ry="2"/>
            <path d="M 60 10 L 80 10 L 80 30 L 60 30 Z"/>
          </clipPath>
          <view id="v2" viewBox="10 20 30 40" preserveAspectRatio="none"/>
        </defs>
      </g>
      <rect width="100" height="100" fill="url(#top) green"/>
    </svg>
    "##;
    let mut doc = parse_svg_with(svg, &SvgParseOptions::web()).unwrap();
    let top = doc.defs.gradients.get("top").expect("hoisted multi-hop gradient");
    assert_eq!(top.stops.len(), 2);
    assert_eq!(top.spread, SpreadMethod::Reflect);
    assert!((top.cx - 0.25).abs() < 1e-4 && (top.cy - 0.75).abs() < 1e-4);
    assert!((top.fx - 0.25).abs() < 1e-4 && (top.fy - 0.75).abs() < 1e-4, "fx/fy default to cx/cy");

    // Standalone feGaussianBlur must NOT synthesize a fake legacy black drop shadow
    assert!(doc.defs.filters.get("just-blur").is_none());
    let f1 = doc.defs.filter_defs.get("f1").expect("filter def parsed");
    assert!(matches!(f1.prims[0].kind, PrimKind::Turbulence { kind: TurbulenceType::FractalNoise, num_octaves: 3, .. }));
    assert!(matches!(f1.prims[1].kind, PrimKind::Lighting { surface_scale, light: Some(LightSource::Point { x, y, z }), .. } if surface_scale == 2.5 && x == 10.0 && y == 20.0 && z == 30.0));

    // ClipPath hit testing on rounded rect & <path>
    let mut budget = SvgBudget::default();
    assert!(hit_test_clip_path(&doc, "cp", [30.0, 20.0], [0.0, 0.0, 100.0, 100.0], &mut budget));
    assert!(!hit_test_clip_path(&doc, "cp", [10.1, 10.1], [0.0, 0.0, 100.0, 100.0], &mut budget), "outside rounded corner");
    assert!(hit_test_clip_path(&doc, "cp", [70.0, 20.0], [0.0, 0.0, 100.0, 100.0], &mut budget), "inside <path>");
    assert!(!hit_test_clip_path(&doc, "cp", [55.0, 20.0], [0.0, 0.0, 100.0, 100.0], &mut budget));

    // View fragment application (#v2 and #svgView(...))
    assert!(apply_svg_view_fragment(&mut doc, "#v2"));
    assert_eq!(doc.viewbox, Some(ViewBox { x: 10.0, y: 20.0, width: 30.0, height: 40.0 }));
    assert_eq!(doc.preserve_aspect_ratio, PreserveAspectRatio::None);
    assert!(apply_svg_view_fragment(&mut doc, "#svgView(viewBox(1,2,3,4);preserveAspectRatio(xMinYMax slice))"));
    assert_eq!(doc.viewbox, Some(ViewBox { x: 1.0, y: 2.0, width: 3.0, height: 4.0 }));

    // 3. Memoized node_local_bbox on 28-deep fill-box groups runs instantaneously (no 2^28 blowup!)
    let mut deep_fb = String::from("<svg viewBox=\"0 0 100 100\">");
    for _ in 0..28 {
        deep_fb.push_str("<g style=\"transform-box: fill-box; transform: translate(1px)\">");
    }
    deep_fb.push_str("<rect width=\"10\" height=\"10\"/>");
    for _ in 0..28 {
        deep_fb.push_str("</g>");
    }
    deep_fb.push_str("</svg>");
    let fb_doc = parse_svg_with(&deep_fb, &SvgParseOptions::web()).unwrap();
    let mut fb_budget = SvgBudget::default();
    let mut cache = BboxCache::default();
    let bb = node_local_bbox(&fb_doc, &fb_doc.nodes[0], (100.0, 100.0), &mut fb_budget, &mut cache).unwrap();
    assert!(fb_budget.visited_nodes < 100, "memoized bbox must stay O(N), visited={}", fb_budget.visited_nodes);
    assert!((bb[0] - 27.0).abs() < 1e-3 && (bb[2] - 37.0).abs() < 1e-3, "bb={bb:?}");

    // 4. Distinct rx/ry in rect_to_path + CssColor::Inherit & transparent
    let rp = rect_to_path(0.0, 0.0, 40.0, 20.0, 10.0, 4.0);
    assert!(!rp.cmds.is_empty());
    assert_eq!(parse_css_color("inherit"), Some(CssColor::Inherit));
    assert_eq!(parse_color("transparent"), Some((0.0, 0.0, 0.0, 0.0)));
}

#[test]
fn the_last_value_of_a_property_in_the_cascade_wins() {
    let props = SvgProps::from_cascade(vec![("x", "1"), ("fill", "red"), ("x", "2"), ("cx", "4"), ("fill", ""), ("x", "3")]);
    let get = |name: &str| props.get(name).map(String::as_str);
    assert_eq!((get("x"), get("fill"), get("cx")), (Some("3"), Some(""), Some("4")));
    assert_eq!((get("y"), get("")), (None, None));
    assert_eq!(props, SvgProps::from_cascade(vec![("cx", "4"), ("fill", ""), ("x", "3")]), "one value a name, whatever the order");
    assert!(SvgProps::from_cascade(Vec::new()).get("x").is_none());

    // attribute < stylesheet (specificity, then order) < inline < `!important`, on the nodes `<use>` keeps
    let svg = r##"<svg viewBox="0 0 10 10"><style>
        rect { stroke: red; stroke-width: 2; opacity: 0.5 !important; }
        rect { stroke-width: 3; }
        .c { stroke: blue; }
      </style>
      <defs><g id="g"><rect class="c" width="7" stroke-width="1" stroke="lime" opacity="1" fill="red" style="fill: lime; opacity: 0.9"/></g></defs>
      <use href="#g"/></svg>"##;
    let doc = parse_svg_with(svg, &SvgParseOptions::web()).unwrap();
    let rect = &doc.defs.nodes_by_id["g"].unresolved.children[0];
    let own = |name: &str| rect.own_props.get(name).map(String::as_str);
    assert_eq!((own("width"), own("stroke-width"), own("stroke")), (Some("7"), Some("3"), Some("blue")));
    assert_eq!((own("fill"), own("opacity"), own("style")), (Some("lime"), Some("0.5"), None));
}

/// Each `<use>` is instantiated where the one before it was: its bounds must be its own.
#[test]
fn document_bounds_measures_every_use_instance() {
    let svg = r##"<svg viewBox="0 0 100 100"><defs>
        <rect id="a" width="5" height="5"/><rect id="b" width="60" height="70"/>
      </defs><use href="#a"/><use href="#b"/></svg>"##;
    let doc = parse_svg_with(svg, &SvgParseOptions::web()).unwrap();
    assert_eq!(doc.compute_bounds(), Some((0.0, 0.0, 60.0, 70.0)));
}

/// The two boxes of a node are cached side by side: having one doesn't answer for the other.
#[test]
fn a_bbox_cache_keeps_a_nodes_local_and_stroke_boxes_apart() {
    let svg = r##"<svg viewBox="0 0 100 100"><g><rect width="10" height="20" stroke="red" stroke-width="4"/><g/></g></svg>"##;
    let doc = parse_svg_with(svg, &SvgParseOptions::web()).unwrap();
    let (mut budget, mut cache) = (SvgBudget::default(), BboxCache::default());
    let basis = (100.0, 100.0);
    let group = &doc.nodes[0];
    let SvgSceneKind::Group(children) = &group.kind else { panic!("a group") };
    for _ in 0..2 {
        for node in [group, &children[0]] {
            assert_eq!(node_local_bbox(&doc, node, basis, &mut budget, &mut cache), Some([0.0, 0.0, 10.0, 20.0]));
            assert_eq!(node_stroke_bbox(&doc, node, basis, &mut budget, &mut cache), Some([-2.0, -2.0, 12.0, 22.0]));
        }
        assert_eq!(node_local_bbox(&doc, &children[1], basis, &mut budget, &mut cache), None, "an empty group has no box");
        assert_eq!(budget.visited_nodes, 3, "each box is worked out once, also one that is none");
    }
}
