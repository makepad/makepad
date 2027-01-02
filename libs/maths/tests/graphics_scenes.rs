//! Every plot and scene: that its points lie where the mathematics puts them, and that each picture is the expression that
//! writes it.

use makepad_maths_core::graphics::plots_media::{great_circles, short_time_spectrum, Manipulate, Setting};
use makepad_maths_core::graphics::{
    AudioView, Axis, Cell, Color, Directive, Gap, GeoNode, GeoPoint, Graphic, Graphic2D, Graphic3D, GraphicGrid, Mesh3D, Node2, Node3, Point2, Point3, RgbaRaster, Style,
};
use makepad_maths_core::expr::Attributes;
use makepad_maths_core::{Expr, Registry, Runtime, SymId};
use std::sync::Arc;

fn picture(source: &str) -> Graphic {
    let r = Runtime::new().run(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    match r.expr {
        Expr::Graphic(g) => (*g).clone(),
        _ => panic!("{source}: {:?}", r.diagnostics),
    }
}

fn flat(source: &str) -> Graphic2D {
    let Graphic::D2(g) = picture(source) else { panic!("{source} is not flat") };
    g
}

fn solid(source: &str) -> Graphic3D {
    let Graphic::D3(g) = picture(source) else { panic!("{source} is not in space") };
    g
}

fn collect<T>(g: &Graphic2D, mut pick: impl FnMut(&Node2, &Style) -> Option<T>) -> Vec<T> {
    let mut out = Vec::new();
    g.walk(&mut |n, s| out.extend(pick(n, s)));
    out
}

fn lines(g: &Graphic2D) -> Vec<Vec<Point2>> {
    collect(g, |n, _| if let Node2::Line(p) = n { Some(p.clone()) } else { None })
}

fn polygons(g: &Graphic2D) -> Vec<Vec<Point2>> {
    collect(g, |n, _| if let Node2::Polygon(p) = n { Some(p.clone()) } else { None })
}

fn meshes(g: &Graphic3D) -> Vec<Mesh3D> {
    let mut out = Vec::new();
    g.walk(&mut |n, _| if let Node3::Mesh(m) = n { out.push((**m).clone()) });
    out
}

fn area(p: &[Point2]) -> f64 {
    (0..p.len()).map(|i| (p[i], p[(i + 1) % p.len()])).map(|(a, b)| a[0] * b[1] - a[1] * b[0]).sum::<f64>() / 2.0
}

fn length(p: Point3) -> f64 {
    p.iter().map(|x| x * x).sum::<f64>().sqrt()
}

fn dot(a: Point3, b: Point3) -> f64 {
    (0..3).map(|i| a[i] * b[i]).sum()
}

fn normal([a, b, c]: [Point3; 3]) -> Point3 {
    let (u, v): (Point3, Point3) = (std::array::from_fn(|i| b[i] - a[i]), std::array::from_fn(|i| c[i] - a[i]));
    [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]]
}

/// A mesh a renderer can draw: indices in range, unit normals on the side of the triangles, and a colour each or none.
fn check_mesh(m: &Mesh3D, what: &str) {
    assert!(!m.triangles.is_empty(), "{what}");
    assert!(m.triangles.iter().flatten().chain(m.lines.iter().flatten()).all(|i| (*i as usize) < m.positions.len()), "{what}");
    assert!(m.positions.iter().flatten().all(|x| x.is_finite()), "{what}");
    assert_eq!(m.normals.len(), m.positions.len(), "{what}");
    assert!(m.normals.iter().all(|n| (length(*n) - 1.0).abs() < 1e-9), "{what}");
    assert!(m.colors.is_empty() || m.colors.len() == m.positions.len(), "{what}");
    let along = m.triangles.iter().filter(|t| {
        let n = normal(t.map(|i| m.positions[i as usize]));
        t.iter().map(|i| dot(n, m.normals[*i as usize])).sum::<f64>() >= 0.0
    });
    assert!(along.count() as f64 > 0.98 * m.triangles.len() as f64, "{what}: normals point to the wrong side");
}

/// Sides that belong to one triangle only: none in a closed surface.
fn open_sides(m: &Mesh3D) -> usize {
    let mut sides = std::collections::HashMap::new();
    for t in &m.triangles {
        for k in 0..3 {
            let (a, b) = (t[k], t[(k + 1) % 3]);
            *sides.entry((a.min(b), a.max(b))).or_insert(0) += 1;
        }
    }
    sides.values().filter(|n| **n != 2).count()
}

#[test]
fn every_scene_is_the_expression_that_writes_it() {
    let sources = [
        "plot(|x| [sin(x), x/3], -3..3, {filling: [rule(1, [2])], axes_label: [x, y], grid: \"automatic\"})",
        "log_log_plot(|x| x**2, 1..1000)",
        "parametric_plot(|t| [cos(3*t), sin(2*t)], 0..2*pi)",
        "polar_plot(|t| 1 + cos(t), 0..2*pi, {polar_grid_lines: \"automatic\"})",
        "number_line_plot(|x| x > 1 && x <= 3, 0..5)",
        "density_plot(|x, y| sin(x)*sin(y), 0..6, 0..6, {plot_points: 12, color_function: \"Inferno\"})",
        "contour_plot(|x, y| x**2 - y**2, -1..1, -1..1, {plot_points: 12, contour_labels: true})",
        "region_plot(|x, y| 1 < x**2 + y**2 < 3, -2..2, -2..2, {plot_points: 20})",
        "complex_plot(|z| (z**2 - 1)/(z + i), (-2 - 2*i)..(2 + 2*i), {plot_points: 12})",
        "vector_plot(|x, y| [-y, x], -1..1, -1..1, {vector_points: 5})",
        "stream_plot(|x, y| [-y, x], -1..1, -1..1, {stream_points: 8})",
        "array_plot([[1, 0], [0, 1]], {mesh: true})",
        "array_plot([[1, 2], [2, 1]], {color_rules: [rule(1, red), rule(2, blue)]})",
        "matrix_plot([[1, -2], [3, 0]])",
        "plot_3d(|x, y| sin(x*y), 0..3, 0..3, {plot_points: 10})",
        "complex_plot_3d(|z| z**2, 1, {plot_points: 10})",
        "parametric_plot_3d(|u, v| [(3 + cos(v))*cos(u), (3 + cos(v))*sin(u), sin(v)], 0..2*pi, 0..2*pi, {plot_points: 12})",
        "parametric_plot_3d(|t| [cos(t), sin(t), t/5], 0..12, {plot_points: 40, color_function: \"Viridis\"})",
        "revolution_plot_3d(|r| r**2, 0..1, {plot_points: 10})",
        "spherical_plot_3d(|t, p| 1 + cos(2*t), 0..pi, 0..2*pi, {plot_points: 12, color: |x, y, z, t, p, r| hue(r)})",
        "contour_plot_3d(|x, y, z| x**2 + y**2 + z**2 == 1, -2..2, -2..2, -2..2, {plot_points: 8})",
        "list_plot_3d([[1, 2, 1, 0], [2, 3, 2, 1], [1, 2, 1, 0]])",
        "list_point_plot_3d([[1, 2, 3], [4, 5, 6], [0, 0, 1]])",
        "list_plot([[1, 3, 2], [2, 1, 4]], {filling: \"axis\", plot_markers: \"automatic\", plot_legends: [\"a\", \"b\"]})",
        "list_line_plot([1, 4, 9], {filling: \"bottom\"})",
        "list_log_plot([1, 10, 100])",
        "bar_chart([rule(\"a\", 1), rule(\"b\", 3)])",
        "histogram([1, 2, 2, 3, 3, 3])",
        "pie_chart([rule(\"a\", 1), rule(\"b\", 3)])",
        "graph_plot([rule(a, b), rule(b, a), rule(b, c), rule(c, c)])",
        "graph_plot_3d([[1, 2], [2, 3], [3, 1], [3, 4]], {vertex_labels: \"automatic\"})",
        "tree_form(sin(x + y)**2)",
        "treemap_chart([rule(\"a\", 5), rule(\"b\", 2), rule(\"c\", 1)])",
        "table_form([[1, 2], [3, 4]], {table_headings: [[\"r\", \"s\"], [\"x\", \"y\"]]})",
        "dataset([{n: 1, p: 2}, {n: 2, q: 3}])",
        "geo_graphics([red, thick, geo_path([geo_position([52, 5]), geo_position([35.7, 139.7]), geo_position([37.8, -122.4])]), geo_marker([52, 5], \"home\"), geo_disk([0, 0], 500*u.km)])",
        "geo_list_plot([[52, 5], [48.9, 2.35]], {joined: true})",
        "audio_plot([0, 0.5, 1, 0.5, 0], {sample_rate: 8000})",
        "spectrogram(|t| sin(500*t), 0..1, {sample_rate: 1024})",
        "musical_score([0, \"E4\", [0, 4, 7], nil, rule(7, 2)], {tempo: 90})",
        "graphics_row([plot(|x| x, 0..1), array_plot([[1, 0]]), musical_score([0]), x**2])",
        "graphics_grid([[contour_plot(|x, y| x*y, 0..1, 0..1, {plot_points: 6})], [plot_3d(|x, y| x, 0..1, 0..1, {plot_points: 4})]])",
        "show(contour_plot(|x, y| x**2 + y**2 == 1, -2..2, -2..2, {plot_points: 20}), vector_plot(|x, y| [x, y], -2..2, -2..2, {vector_points: 4}))",
    ];
    let mut env = Runtime::new();
    for source in sources {
        let g = picture(source);
        let written = g.to_expr();
        assert_eq!(Graphic::from_expr(&written).as_ref(), Ok(&g), "{source}");
        env.env_mut().refuel();
        assert_eq!(env.env_mut().evaluate(&written), Ok(Expr::from(g)), "{source}");
    }
}

#[test]
fn any_scene_changes_its_colours() {
    let mut env = Runtime::new();
    let red = |g: &Graphic| g.to_expr().contains(&Expr::sym("Red"));
    for source in [
        "contour_plot(|x, y| x**2 + y**2 == 1, -2..2, -2..2, {plot_points: 16, contour_style: red})",
        "parametric_plot_3d(|t| [cos(t), sin(t), t], 0..6, {plot_points: 20, plot_style: red})",
        "graph_plot([rule(1, 2)], {vertex_style: red})",
        "geo_graphics([red, geo_marker([1, 2])])",
    ] {
        let Ok(Expr::Graphic(before)) = env.value_of(source) else { panic!("{source}") };
        let after = Graphic::from_expr(&before.to_expr().replace_sym(SymId::new("Red"), &Expr::sym("Blue"))).unwrap();
        assert!(red(&before) && !red(&after), "{source}");
        assert!(after.to_expr().contains(&Expr::sym("Blue")), "{source}");
    }
}

/// A host that samples by itself has the formula with the names of the numbers, and their values beside it.
#[test]
fn a_host_draws_its_own_plots() {
    let mut registry = (*Registry::standard()).clone();
    registry.with("Plot", Attributes::HOLD_ALL, "plot(|x| f, a..b)", |env, args| {
        let slider = env.definition(SymId::new("a")).cloned();
        Ok(slider.map(|a| Expr::list([args[0].clone(), a])))
    });
    let mut env = Runtime::with_registry(Arc::new(registry));
    for a in [2, 3] {
        env.run(&format!("a = {a}")).unwrap();
        assert_eq!(env.value_of("plot(|x| sin(a*x), 0..1)").unwrap().to_string(), format!("[sin(a*x), {a}]"));
    }
    // A point keeps its coordinates as names too, also where they are 0 or 1.
    let line = |env: &mut Runtime, at: &str| {
        env.run(&format!("p = {at}")).unwrap();
        env.value_of("plot(|x| p[0]*x + p[1], 0..1)").unwrap()
    };
    let (first, second) = (line(&mut env, "[0.5, 2.5]"), line(&mut env, "[0, 1]"));
    assert_eq!((&first, first.variables().len()), (&second, 3), "{first}");
}

#[test]
fn plots_fill_label_and_scale() {
    // Between the sine and the axis over a whole turn: two areas of 2.
    let g = flat("plot(|x| sin(x), 0..2*pi, {filling: \"axis\"})");
    let areas: Vec<f64> = polygons(&g).iter().map(|p| area(p).abs()).collect();
    assert!(areas.len() == 2 && areas.iter().all(|a| (a - 2.0).abs() < 1e-3), "{areas:?}");
    assert!(collect(&g, |n, s| matches!(n, Node2::Polygon(_)).then_some(s.opacity)).iter().all(|o| *o < 0.5));
    let between = flat("plot(|x| [x, x**2], 0..1, {filling: [[1, [2]]]})");
    assert!((polygons(&between).iter().map(|p| area(p).abs()).sum::<f64>() - 1.0 / 6.0).abs() < 1e-4);
    for (fill, expected) in [("\"bottom\"", 0.0), ("\"top\"", 3.0), ("1", 1.0)] {
        let g = flat(&format!("plot(|x| 2, 0..1, {{filling: {fill}, plot_range: [0, 3]}})"));
        let p = &polygons(&g)[0];
        assert!(p.iter().any(|p| p[1] == expected) && p.iter().any(|p| p[1] == 2.0), "{fill}: {p:?}");
    }
    let g = flat("plot(|x| x, 0..1, {axes_label: [\"t\", \"h\"], plot_label: \"up\", frame: true, grid: \"automatic\", aspect: 1, plot_style: [red, thick]})");
    assert!(g.frame.frame && g.frame.grid && g.frame.title == Some(Expr::string("up")) && g.frame.x.label == Some(Expr::string("t")));

    // Units name the axes, and curves in different units of one kind share them.
    let g = flat("plot(|t| [t*9.81*u.m/u.s**2, 1*u.km/u.hour], 0*u.s..2*u.s)");
    assert_eq!(g.frame.x.label, Some(Expr::string("s")));
    assert_eq!(g.frame.x.range, Some([0.0, 2.0]));
    assert!(g.frame.y.label.is_some(), "{:?}", g.frame);
    let last = *g.curves()[0].segs[0].points.last().unwrap();
    assert!((last[1] - 19.62).abs() < 1e-9, "{last:?}");
    let slow = g.curves()[1].segs[0].points[0];
    assert!((slow[1] - 1.0 / 3.6).abs() < 1e-9, "{slow:?}");
}

#[test]
fn logarithmic_plots_are_straight_where_they_should_be() {
    let g = flat("log_plot(|x| e**x, 0..10)");
    let points = &g.curves()[0].segs[0].points;
    assert!(points.iter().all(|p| (p[1].ln() - p[0]).abs() < 1e-9), "{points:?}");
    let g = flat("log_log_plot(|x| x**3, 1/100..100)");
    let points = &g.curves()[0].segs[0].points;
    assert!(points.iter().all(|p| (p[1].ln() - 3.0 * p[0].ln()).abs() < 1e-9));
    // As many samples between 0.01 and 1 as between 1 and 100.
    let below = points.iter().filter(|p| p[0] < 1.0).count();
    assert!((below as f64 / points.len() as f64 - 0.5).abs() < 0.05, "{below} of {}", points.len());
    let g = flat("log_linear_plot(|x| ln(x), 1..1000)");
    assert!(g.curves()[0].segs[0].points.iter().all(|p| (p[0].ln() - p[1]).abs() < 1e-9));
    // Where the function is not positive there is nothing.
    let g = flat("log_plot(|x| x, -1..1)");
    assert!(g.curves()[0].segs.iter().flat_map(|s| &s.points).all(|p| p[0] > 0.0 && p[1] > 0.0));
    let r = Runtime::new().run("log_log_plot(|x| x, 0..1)").unwrap();
    assert!(r.diagnostics.iter().any(|d| d.contains("above 0")), "{:?}", r.diagnostics);
}

#[test]
fn curves_by_a_parameter_bend_and_break() {
    let g = flat("parametric_plot(|t| [cos(t), sin(t)], 0..2*pi)");
    let circle = &lines(&g)[0];
    assert!(circle.iter().all(|p| (p[0].hypot(p[1]) - 1.0).abs() < 1e-12));
    // Also the middles of the pieces, within what an eye can see.
    assert!(circle.windows(2).all(|w| (0.5 * (w[0][0] + w[1][0])).hypot(0.5 * (w[0][1] + w[1][1])) > 0.999));
    assert!((area(circle) - std::f64::consts::PI).abs() < 1e-2);
    assert_eq!(lines(&flat("parametric_plot(|t| [[t, t], [t, t**2]], 0..1)")).len(), 2);
    let broken = lines(&flat("parametric_plot(|t| [t, tan(t)], 0..3)"));
    assert!(broken.iter().flat_map(|l| l.windows(2)).all(|w| !(w[0][1] > 5.0 && w[1][1] < -5.0)), "joined across the pole");
    let g = flat("polar_plot(|a| 1 + cos(a), 0..2*pi)");
    assert!((area(&lines(&g)[0]) - 1.5 * std::f64::consts::PI).abs() < 1e-2);
    assert!(!collect(&flat("polar_plot(|a| 1, 0..2*pi, {polar_grid_lines: \"automatic\"})"), |n, _| matches!(n, Node2::Circle(_)).then_some(())).is_empty());
}

#[test]
fn number_lines_tell_open_ends_from_closed_ones() {
    let gaps = |s: &str| flat(s).curves()[0].gaps.clone();
    assert_eq!(gaps("number_line_plot(|x| 1 < x <= 3, 0..5)"), [Gap::Hole { at: [1.0, 0.5] }, Gap::Filled { at: [3.0, 0.5] }]);
    let run = flat("number_line_plot(|x| x**2 >= 2, -3..3)").curves().remove(0);
    let ends: Vec<f64> = run.gaps.iter().map(|g| if let Gap::Filled { at } = g { at[0] } else { panic!("{g:?}") }).collect();
    assert!(run.segs.len() == 2 && (ends[0] + 2f64.sqrt()).abs() < 1e-12 && (ends[1] - 2f64.sqrt()).abs() < 1e-12);
    // One point alone, and one left out.
    assert_eq!(gaps("number_line_plot(|x| x == 2, 0..5)"), [Gap::Filled { at: [2.0, 0.5] }]);
    let run = flat("number_line_plot(|x| x != 2, 0..5)").curves().remove(0);
    assert!(run.segs.len() == 2 && run.gaps.iter().all(|g| *g == Gap::Hole { at: [2.0, 0.5] }));
    // The sign turns at a pole, where the condition does not hold.
    assert!(gaps("number_line_plot(|x| 1/x > 0, -1..1)").iter().all(|g| *g == Gap::Hole { at: [0.0, 0.5] }));
    assert_eq!(gaps("number_line_plot([1, 4, 9])").len(), 3);
}

fn raster(g: &Graphic2D) -> makepad_maths_core::graphics::Raster {
    collect(g, |n, _| if let Node2::Raster(r) = n { Some(r.clone()) } else { None }).remove(0)
}

fn image(source: &str) -> RgbaRaster {
    collect(&flat(source), |n, _| if let Node2::RgbaRaster(r) = n { Some(r.clone()) } else { None }).remove(0)
}

#[test]
fn contours_lie_on_their_function() {
    let g = flat("contour_plot(|x, y| x**2 + y**2 == 1, -2..2, -2..2)");
    let circle = lines(&g);
    assert_eq!(circle.len(), 1);
    assert_eq!(circle[0].first(), circle[0].last());
    assert!(circle[0].iter().all(|p| (p[0].hypot(p[1]) - 1.0).abs() < 1e-12));
    // The larger values are on the left of a line: outside, so it goes clockwise.
    assert!((area(&circle[0]) + std::f64::consts::PI).abs() < 5e-3, "{}", area(&circle[0]));

    let g = flat("contour_plot(|x, y| x**2 + y**2, -2..2, -2..2, {contours: [1, 4, 6]})");
    assert_eq!((raster(&g).columns, raster(&g).values.len()), (96, 96 * 96));
    let radii: Vec<f64> = lines(&g).iter().map(|l| l[0][0].hypot(l[0][1])).collect();
    // A radius of 2 touches the sides; that of the last one leaves four arcs in the corners.
    assert!(radii.iter().all(|r| [1.0, 2.0, 6f64.sqrt()].iter().any(|e| (r - e).abs() < 1e-9)), "{radii:?}");
    assert_eq!(radii.iter().filter(|r| **r > 2.1).count(), 4);
    assert_eq!(lines(&flat("contour_plot(|x, y| x, 0..1, 0..1, {contours: 3, contour_shading: false})")).len(), 3);

    // Two branches that do not meet, and a pole that is no contour.
    let hyperbola = lines(&flat("contour_plot(|x, y| x*y == 1/100, -1..1, -1..1)"));
    assert!(hyperbola.len() == 2 && hyperbola.iter().flatten().all(|p| (p[0] * p[1] - 0.01).abs() < 1e-12));
    assert!(lines(&flat("contour_plot(|x, y| 1/(x - 0.3) == 0, -1..1, -1..1)")).is_empty());
}

#[test]
fn fields_have_their_values() {
    let r = raster(&flat("density_plot(|x, y| x + 10*y, 0..1, 0..1, {plot_points: [4, 2]})"));
    let near = |a: f64, b: f64| (a - b).abs() < 1e-12;
    assert!(r.columns == 4 && near(r.values[0], 0.125 + 2.5) && near(r.values[7], 0.875 + 7.5), "{:?}", r.values);
    // A pole leaves the colours to the rest.
    assert!(raster(&flat("density_plot(|x, y| 1/(x**2 + y**2), -1..1, -1..1)")).range[1] < 100.0);

    let ring = flat("region_plot(|x, y| 1 < x**2 + y**2 < 4, -3..3, -3..3)");
    let areas = polygons(&ring);
    assert_eq!(areas.len(), 1, "a ring is one outline with its hole joined to it");
    assert!((area(&areas[0]) - 3.0 * std::f64::consts::PI).abs() < 0.03, "{}", area(&areas[0]));
    let edges = lines(&ring);
    assert!(edges.len() == 2 && edges.iter().flatten().all(|p| (p[0].hypot(p[1]) - 1.0).abs() < 1e-9 || (p[0].hypot(p[1]) - 2.0).abs() < 1e-9));
    // Up to the border, where there is an area but no edge.
    let half = flat("region_plot(|x, y| x > 0, -1..1, -1..1)");
    assert!((area(&polygons(&half)[0]) - 2.0).abs() < 1e-9 && lines(&half).len() == 1);
    let holes = flat("region_plot(|x, y| sin(x)**2 + sin(y)**2 > 0.3, -4..4, -4..4)");
    let filled: f64 = polygons(&holes).iter().map(|p| area(p)).sum();
    let counted = raster(&flat("density_plot(|x, y| when(sin(x)**2 + sin(y)**2 > 0.3, 1, 0), -4..4, -4..4, {plot_points: 200})")).values.iter().sum::<f64>() * 64.0 / 40000.0;
    assert!((filled - counted).abs() < 0.3, "{filled} {counted}");
}

#[test]
fn complex_plots_show_zeros_poles_and_angles() {
    let light = |r: &RgbaRaster, x: f64, y: f64| {
        let rows = r.pixels.len() / 4 / r.columns;
        let at = |v: f64, k: usize, n: usize| (((v - r.min[k]) / (r.max[k] - r.min[k]) * n as f64) as usize).min(n - 1);
        let i = 4 * (at(y, 1, rows) * r.columns + at(x, 0, r.columns));
        (f64::from(r.pixels[i]), f64::from(r.pixels[i + 1]), f64::from(r.pixels[i + 2]))
    };
    let sum = |c: (f64, f64, f64)| c.0 + c.1 + c.2;
    // (z^2 - 1)/(z + 1) is z - 1 but for the point it leaves out.
    let r = image("complex_plot(|z| (z**2 - 1)/(z + 1), (-2 - 2*i)..(2 + 2*i))");
    assert!(sum(light(&r, 1.0, 0.0)) < 160.0 && sum(light(&r, -1.0, 0.01)) > 250.0);
    let r = image("complex_plot(|z| z**3 - 1, 2)");
    for k in 0..3 {
        let (s, c) = (std::f64::consts::TAU * f64::from(k) / 3.0).sin_cos();
        assert!(sum(light(&r, c, s)) < 250.0, "root {k}: {:?}", light(&r, c, s));
    }
    let r = image("complex_plot(|z| 1/z**2, 2)");
    assert!(sum(light(&r, 0.0, 0.0)) > 700.0);
    // The hue goes around: red on the positive axis, blue-green on the negative one.
    let r = image("complex_plot(|z| z, 2)");
    let (right, left) = (light(&r, 1.5, 0.01), light(&r, -1.5, 0.01));
    assert!(right.0 > right.1.max(right.2) && left.0 < left.1.min(left.2), "{right:?} {left:?}");
    assert_eq!(Color::of_phase(0.0), Color::of_phase(1.0));
}

#[test]
fn arrows_and_streamlines_follow_the_field() {
    let g = flat("vector_plot(|x, y| [-y, x], -1..1, -1..1)");
    let arrows = collect(&g, |n, _| if let Node2::Arrow(p) = n { Some(p.clone()) } else { None });
    assert_eq!(arrows.len(), 256);
    for a in &arrows {
        let (m, d) = ([0.5 * (a[0][0] + a[1][0]), 0.5 * (a[0][1] + a[1][1])], [a[1][0] - a[0][0], a[1][1] - a[0][1]]);
        assert!((m[0] * d[0] + m[1] * d[1]).abs() < 1e-12 && m[0] * d[1] - m[1] * d[0] > 0.0);
    }
    let g = flat("stream_plot(|x, y| [-y, x], -1..1, -1..1)");
    let pieces = collect(&g, |n, _| if let Node2::Arrow(p) | Node2::Line(p) = n { Some(p.clone()) } else { None });
    assert!(pieces.len() > 20);
    for p in &pieces {
        let radii: Vec<f64> = p.iter().map(|p| p[0].hypot(p[1])).collect();
        assert!(radii.iter().all(|r| (r - radii[0]).abs() < 2e-3), "a circle drifts: {radii:?}");
    }
    // The lines fill the picture: each cell of a coarse grid has one nearby.
    let points: Vec<Point2> = collect(&flat("stream_plot(|x, y| [1, sin(3*x)], -2..2, -2..2)"), |n, _| if let Node2::Arrow(p) | Node2::Line(p) = n { Some(p.clone()) } else { None }).concat();
    for i in 0..100 {
        let c = [-1.8 + 0.4 * f64::from(i % 10), -1.8 + 0.4 * f64::from(i / 10)];
        assert!(points.iter().any(|p| (p[0] - c[0]).hypot(p[1] - c[1]) < 0.35), "nothing near {c:?}");
    }
}

#[test]
fn arrays_have_their_first_row_on_top() {
    let r = raster(&flat("array_plot([[1, 0, 0], [0, 0, 5]])"));
    assert_eq!((r.columns, &r.values[..], r.range), (3, &[0.0, 0.0, 5.0, 1.0, 0.0, 0.0][..], [0.0, 5.0]));
    assert_eq!((r.colors.at(0.0).to_bytes(), r.colors.at(1.0).to_bytes()), ([255; 4], [0, 0, 0, 255]));
    let g = flat("matrix_plot([[1, -4], [0, 2]])");
    assert_eq!(raster(&g).range, [-4.0, 4.0]);
    assert_eq!(raster(&g).colors.at(0.5).to_bytes(), [255; 4]);
    // The rows are numbered from the top.
    assert_eq!(g.frame.y.ticks, Some(vec![(1.5, Expr::int(1)), (0.5, Expr::int(2))]));
    let r = image("array_plot([[1, 2], [3, 1]], {color_rules: [rule(1, red), rule(2, blue), [\"other\", white]]})");
    assert_eq!(r.pixels[..8], [255, 255, 255, 255, 255, 0, 0, 255]);
}

#[test]
fn surfaces_lie_on_their_functions() {
    let g = solid("plot_3d(|x, y| x**2 - y**2, -1..1, -1..1)");
    let m = &meshes(&g)[0];
    check_mesh(m, "saddle");
    assert!(!m.colors.is_empty() && m.lines.len() >= 30);
    for (p, n) in m.positions.iter().zip(&m.normals) {
        assert!((p[2] - (p[0] * p[0] - p[1] * p[1])).abs() < 1e-12);
        let slope = [-2.0 * p[0], 2.0 * p[1], 1.0];
        assert!((dot(*n, slope) / length(slope) - 1.0).abs() < 1e-9, "{p:?} {n:?}");
    }
    // A pole is cut off flat, and does not hide the rest.
    let g = solid("plot_3d(|x, y| 1/(x**2 + y**2), -1..1, -1..1)");
    let top = g.frame.axes[2].range.unwrap()[1];
    let m = &meshes(&g)[0];
    check_mesh(m, "pole");
    assert!(top < 100.0 && m.positions.iter().all(|p| p[2] <= top) && m.positions.iter().any(|p| p[2] == top), "{top}");
    let m = &meshes(&solid("plot_3d(|x, y| x + y, 0..1, 0..1, {plot_range: [0.5, 1], mesh: nil})"))[0];
    assert!(m.lines.is_empty() && m.positions.iter().all(|p| (0.5..=1.0).contains(&p[2])));

    let g = solid("complex_plot_3d(|z| (z**2 - 1)/z, (-2 - 2*i)..(2 + 2*i), {plot_points: 40, mesh: 15})");
    let m = &meshes(&g)[0];
    check_mesh(m, "complex");
    assert!(m.lines.len() > 34, "the powers of 2 have lines beside those of the mesh: {}", m.lines.len());
}

#[test]
fn surfaces_by_parameters() {
    let g = solid("parametric_plot_3d(|u, v| [(3 + cos(v))*cos(u), (3 + cos(v))*sin(u), sin(v)], 0..2*pi, 0..2*pi)");
    let m = &meshes(&g)[0];
    check_mesh(m, "torus");
    for (p, n) in m.positions.iter().zip(&m.normals) {
        let ring = p[0].hypot(p[1]);
        assert!(((ring - 3.0).powi(2) + p[2] * p[2] - 1.0).abs() < 1e-9);
        let out = [(ring - 3.0) * p[0] / ring, (ring - 3.0) * p[1] / ring, p[2]];
        assert!((dot(out, *n).abs() - 1.0).abs() < 1e-6, "{p:?} {n:?}");
    }
    let g = solid("spherical_plot_3d(|t, p| 2, 0..pi, 0..2*pi)");
    let m = &meshes(&g)[0];
    check_mesh(m, "sphere");
    // The poles too, where the grid shrinks to a point.
    assert!(m.positions.iter().zip(&m.normals).all(|(p, n)| (length(*p) - 2.0).abs() < 1e-12 && dot(*p, *n) > 1.999), "sphere");
    let hue = &meshes(&solid("spherical_plot_3d(|t, p| abs(cos(t)), 0..pi, 0..2*pi, {points: 24, color: |x, y, z, t, p| hue(p)})"))[0];
    check_mesh(hue, "function of phi");
    assert!(hue.colors.iter().any(|c| c.b > 0.9 && c.r < 0.3) && hue.colors.iter().any(|c| c.r > 0.9 && c.b < 0.3));
    for (what, source) in [
        ("paraboloid", "revolution_plot_3d(|r| r**2, 0..1)"),
        ("vase", "revolution_plot_3d(|t| [2 + sin(t), t], 0..6)"),
        ("Klein bottle", "parametric_plot_3d(|u, v| [(2 + cos(u/2)*sin(v) - sin(u/2)*sin(2*v))*cos(u), (2 + cos(u/2)*sin(v) - sin(u/2)*sin(2*v))*sin(u), sin(u/2)*sin(v) + cos(u/2)*sin(2*v)], 0..2*pi, 0..2*pi)"),
        ("Moebius strip", "parametric_plot_3d(|u, v| [(1 + v*cos(u/2))*cos(u), (1 + v*cos(u/2))*sin(u), v*sin(u/2)], 0..2*pi, -0.4..0.4)"),
        ("Enneper", "parametric_plot_3d(|u, v| [u - u**3/3 + u*v**2, v - v**3/3 + v*u**2, u**2 - v**2], -2..2, -2..2)"),
    ] {
        check_mesh(&meshes(&solid(source))[0], what);
    }
    let mut tubes = Vec::new();
    solid("parametric_plot_3d(|t| [sin(t) + 2*sin(2*t), cos(t) - 2*cos(2*t), -sin(3*t)], 0..2*pi)").walk(&mut |n, _| if let Node3::Tube { path, radius } = n { tubes.push((path.clone(), *radius)) });
    let (path, radius) = &tubes[0];
    assert!(tubes.len() == 1 && path.len() > 200 && *radius > 0.0 && length(std::array::from_fn(|i| path[0][i] - path[path.len() - 1][i])) < 1e-9);
    // A solution of differential equations is a curve like any other.
    let orbit = "let [x, y, z] = ndsolve(|t, x, y, z| [10*(y - x), x*(28 - z) - y, x*y - 8/3*z], [1, 1, 1], 0..2)\nparametric_plot_3d(|t| [x(t), y(t), z(t)], 0..2, {points: 60, color: \"inferno\"})";
    let mut colors = Vec::new();
    solid(orbit).walk(&mut |n, s| if let Node3::Tube { .. } = n { colors.push(s.color) });
    assert!(colors.len() > 50 && colors[0] != colors[colors.len() - 1]);
}

#[test]
fn marching_cubes_find_the_sphere() {
    let g = solid("contour_plot_3d(|x, y, z| x**2 + y**2 + z**2 == 1, -1.5..1.5, -1.5..1.5, -1.5..1.5, {mesh: nil})");
    let m = &meshes(&g)[0];
    check_mesh(m, "sphere");
    for (p, n) in m.positions.iter().zip(&m.normals) {
        assert!((length(*p) - 1.0).abs() < 1e-10, "{p:?}");
        assert!((dot(*p, *n) - 1.0).abs() < 1e-8, "the normal at {p:?} is {n:?}");
    }
    // Closed, and of one piece without a handle: V - E + F = 2.
    assert_eq!(open_sides(m), 0);
    assert_eq!(m.positions.len() as i64 - m.triangles.len() as i64 / 2, 2);
    let volume: f64 = m.triangles.iter().map(|t| t.map(|i| m.positions[i as usize])).map(|t| dot(t[0], normal(t)) / 6.0).sum();
    assert!((volume - 4.0 / 3.0 * std::f64::consts::PI).abs() < 0.03, "{volume}");
}

#[test]
fn marching_cubes_keep_the_shape_of_a_surface() {
    // A torus has one handle: V - E + F = 0.
    let torus = "contour_plot_3d(|x, y, z| (sqrt(x**2 + y**2) - 1)**2 + z**2 == 0.16, -1.6..1.6, -1.6..1.6, -0.7..0.7, {plot_points: 24, mesh: nil})";
    let m = &meshes(&solid(torus))[0];
    check_mesh(m, "torus");
    assert_eq!((open_sides(m), m.positions.len() as i64 - m.triangles.len() as i64 / 2), (0, 0));

    let gyroid = "contour_plot_3d(|x, y, z| sin(x)*cos(y) + sin(y)*cos(z) + sin(z)*cos(x) == 0, -pi..pi, -pi..pi, -pi..pi, {color_function: \"Viridis\"})";
    let m = &meshes(&solid(gyroid))[0];
    check_mesh(m, "gyroid");
    assert!(m.triangles.len() > 5000 && !m.colors.is_empty() && !m.lines.is_empty());
    let f = |p: &Point3| p[0].sin() * p[1].cos() + p[1].sin() * p[2].cos() + p[2].sin() * p[0].cos();
    let corners: std::collections::HashSet<u32> = m.triangles.iter().flatten().copied().collect();
    assert!(corners.iter().all(|i| f(&m.positions[*i as usize]).abs() < 1e-10));

    // Every way a cube can be cut: a coarse grid over a function without any order, with no cracks inside the box.
    let rough = "contour_plot_3d(|x, y, z| sin(7*x + 3*y) + sin(5*y - 8*z) + sin(9*z + 4*x) == 0.1, -1..1, -1..1, -1..1, {plot_points: 12, mesh: nil})";
    let m = &meshes(&solid(rough))[0];
    let mut sides = std::collections::HashMap::new();
    for t in &m.triangles {
        for k in 0..3 {
            *sides.entry((t[k], t[(k + 1) % 3])).or_insert(0) += 1;
        }
    }
    let on_wall = |a: u32, b: u32| (0..3).any(|k| [a, b].iter().all(|i| (m.positions[*i as usize][k].abs() - 1.0).abs() < 1e-9 && m.positions[*i as usize][k] == m.positions[a as usize][k]));
    for ((a, b), n) in &sides {
        assert!(*n == 1 && (sides.contains_key(&(*b, *a)) || on_wall(*a, *b)), "a crack at {:?}", m.positions[*a as usize]);
    }
    assert_eq!(meshes(&solid("contour_plot_3d(|x, y, z| x**2 + y**2 + z**2, -1..1, -1..1, -1..1, {contours: [0.3, 0.6], plot_points: 10})")).len(), 2);
}

#[test]
fn surfaces_from_data() {
    let g = solid("list_plot_3d(table(|y, x| x*y, 0..=4, 0..=5))");
    let m = &meshes(&g)[0];
    check_mesh(m, "matrix");
    // The rows go along y.
    assert!((m.positions.len(), m.triangles.len()) == (30, 40) && m.positions.contains(&[6.0, 5.0, 20.0]));
    // Scattered points: the triangles cover the square once.
    let g = solid("list_plot_3d(flatten(table(|x, y| [x + 0.3*sin(5*x*y), y + 0.3*cos(7*x), x*y], 0..=6, 0..=6), 1))");
    let m = &meshes(&g)[0];
    check_mesh(m, "scattered");
    assert_eq!(m.positions.len(), 49);
    let regular = &meshes(&solid("list_plot_3d(flatten(table(|x, y| [x, y, x + y], 0..=5, 0..=5), 1))"))[0];
    let covered: f64 = regular.triangles.iter().map(|t| normal(t.map(|i| regular.positions[i as usize]))[2] / 2.0).sum();
    assert!((covered - 25.0).abs() < 1e-9 && regular.triangles.len() == 50, "{covered} {}", regular.triangles.len());
    let mut points = Vec::new();
    solid("list_point_plot_3d([[[1, 2, 3], [4, 5, 6]], [[0, 0, 1]]])").walk(&mut |n, _| if let Node3::Points(p) = n { points.push(p.len()) });
    assert_eq!(points, [2, 1]);
}

#[test]
fn data_becomes_points_lines_and_bars() {
    let points = |s: &str| collect(&flat(s), |n, _| if let Node2::Points(p) = n { Some(p.clone()) } else { None });
    assert_eq!(points("list_plot([3, 1, 2])"), [[[1.0, 3.0], [2.0, 1.0], [3.0, 2.0]]]);
    assert_eq!(points("list_plot([[0, 3], [5, 1]])"), [[[0.0, 3.0], [5.0, 1.0]]]);
    assert_eq!(points("list_plot([[1, 2, 3], [3, 2, 1]])").len(), 2);
    assert_eq!(points("list_log_plot([1, 0, 100])")[0].len(), 2, "0 has no place on a logarithmic axis");
    assert_eq!(lines(&flat("list_line_plot([1, 2, x, 4, 5])")).len(), 2, "a missing value breaks the line");
    assert_eq!(lines(&flat("list_plot([1, -2, 3], {filling: \"axis\"})")), [[[1.0, 0.0], [1.0, 1.0]], [[2.0, 0.0], [2.0, -2.0]], [[3.0, 0.0], [3.0, 3.0]]]);
    assert_eq!(polygons(&flat("list_plot([[1, 2], [3, 4], [5, 6]], {plot_markers: \"automatic\"})")).len(), 3);
    assert_eq!(flat("list_plot([1*u.km, 1500*u.m])").frame.y.label, Some(Expr::string("km")));

    let bars = |s: &str| collect(&flat(s), |n, _| if let Node2::Rectangle { min, max } = n { Some((*min, *max)) } else { None });
    let heights: Vec<f64> = bars("bar_chart([1, -2, 3])").iter().map(|b| b.1[1] - b.0[1]).collect();
    assert_eq!(heights, [1.0, 2.0, 3.0]);
    let stacked = bars("bar_chart([[1, 2], [3, 4]], {chart_layout: \"Stacked\"})");
    assert_eq!((stacked[1].0[1], stacked[1].1[1], stacked[3].1[1]), (1.0, 3.0, 7.0));
    let g = flat("bar_chart([4, 5], {chart_labels: [\"a\", \"b\"]})");
    assert_eq!(g.frame.x.ticks, Some(vec![(1.0, Expr::string("a")), (2.0, Expr::string("b"))]));

    let counts = |s: &str| bars(s).iter().map(|b| b.1[1]).collect::<Vec<_>>();
    assert_eq!(counts("histogram([1, 1.5, 2, 2.5, 3], 2)"), [2.0, 3.0]);
    assert_eq!(counts("histogram([1, 2, 3, 4], [1, 5, 2])"), [2.0, 2.0]);
    // Every value is in one bin, however the bins are chosen.
    for spec in ["", ", \"Scott\"", ", \"Sturges\"", ", [0.7]", ", 13"] {
        let data = format!("histogram(table(|k| sin(k**2), 1..=200){spec})");
        assert_eq!(counts(&data).iter().sum::<f64>(), 200.0, "{spec}");
    }
    let density: f64 = bars("histogram(table(|k| sin(k**2), 1..=200), \"automatic\", \"pdf\")").iter().map(|b| (b.1[0] - b.0[0]) * b.1[1]).sum();
    assert!((density - 1.0).abs() < 1e-12);

    let arcs = collect(&flat("pie_chart([1, 1, 2])"), |n, _| if let Node2::Disk(d) = n { d.arc } else { None });
    let turns: Vec<f64> = arcs.iter().map(|a| (a[1] - a[0]) / std::f64::consts::TAU).collect();
    assert!(turns.iter().zip([0.25, 0.25, 0.5]).all(|(a, b)| (a - b).abs() < 1e-12), "{turns:?}");
}

#[test]
fn networks_unfold() {
    let disks = |g: &Graphic2D| collect(g, |n, _| if let Node2::Disk(d) = n { Some(d.center) } else { None });
    let g = flat("graph_plot([rule(1, 2), rule(2, 3), rule(3, 4), rule(4, 1), undirected_edge(1, 3)])");
    assert_eq!(disks(&g).len(), 4);
    assert_eq!((collect(&g, |n, _| matches!(n, Node2::Arrow(_)).then_some(())).len(), lines(&g).len()), (4, 1));
    // A path of 30 vertices lies stretched out, not folded up.
    let p = disks(&flat("graph_plot(table(|k| [k, k + 1], 1..=29))"));
    let far = |a: Point2, b: Point2| (a[0] - b[0]).hypot(a[1] - b[1]);
    assert!(far(p[0], p[29]) > 0.6 * p.windows(2).map(|w| far(w[0], w[1])).sum::<f64>());
    // The vertices of a circle are as far apart as they can be.
    let ring = disks(&flat("graph_plot(table(|k| [k, modulo(k, 12) + 1], 1..=12), {graph_layout: \"CircularEmbedding\"})"));
    assert!(ring.windows(2).all(|w| (far(w[0], w[1]) - far(ring[0], ring[1])).abs() < 1e-9));
    // Parts without an edge between them lie beside each other, none over another.
    let p = disks(&flat("graph_plot(flatten(table(|k| [[10*k, 10*k + 1], [10*k + 1, 10*k + 2], [10*k + 2, 10*k]], 1..=9), 1))"));
    let boxes: Vec<[Point2; 2]> = p.chunks(3).map(|c| [f64::min, f64::max].map(|f| [0, 1].map(|k| c.iter().map(|p| p[k]).reduce(f).unwrap()))).collect();
    assert!(boxes.len() == 9 && boxes.iter().enumerate().all(|(i, a)| boxes[..i].iter().all(|b| (0..2).any(|k| a[1][k] < b[0][k] || b[1][k] < a[0][k]))));
    assert_eq!(disks(&flat("graph_plot([[0, 1, 0], [1, 0, 1], [0, 1, 0]], {graph_layout: \"SpectralEmbedding\"})")).len(), 3);
    assert_eq!(disks(&flat("graph_plot(graph([1, 2, 3, 4], [rule(1, 2)]))")).len(), 4);

    let mut spheres = Vec::new();
    let mut rods = 0;
    solid("graph_plot_3d(flatten(table(|i, j, k| [[100*i + 10*j + k, 100*(modulo(i, 4) + 1) + 10*j + k]], 1..=4, 1..=4, 1..=4), 3))").walk(&mut |n, s| match n {
        Node3::Sphere { center, .. } => spheres.push((*center, s.color)),
        Node3::Cylinder { .. } => rods += 1,
        _ => {}
    });
    assert_eq!((spheres.len(), rods), (64, 64));
    assert!(spheres[0].1 != spheres[63].1 && spheres.iter().enumerate().all(|(i, a)| spheres[..i].iter().all(|b| a.0 != b.0)));
    // A network of thousands, as hypergraphs grow.
    let big = solid("graph_plot_3d(flatten(table(|i, j| [[40*i + j, 40*i + j + 1], [40*i + j, 40*i + j + 40]], 0..=29, 0..=38), 2))");
    let b = big.bounds();
    assert!((0..2).all(|k| b.range(k).unwrap()[1] - b.range(k).unwrap()[0] > 15.0), "the sheet is crumpled: {b:?}");
}

#[test]
fn trees_and_areas_have_room() {
    let g = flat("tree_form((a + b)**2/sin(x*y))");
    let boxes = collect(&g, |n, _| if let Node2::Rectangle { min, max } = n { Some((*min, *max)) } else { None });
    let apart = |a: &(Point2, Point2), b: &(Point2, Point2)| (0..2).any(|k| a.1[k] <= b.0[k] || b.1[k] <= a.0[k]);
    assert!(boxes.iter().enumerate().all(|(i, a)| boxes[..i].iter().all(|b| apart(a, b))));
    let text = collect(&g, |n, _| if let Node2::Text(l) = n { Some(l.content.to_string()) } else { None });
    assert!(text.len() == boxes.len() && text.contains(&"\"sin\"".to_string()) && text.contains(&"a".to_string()), "{text:?}");
    assert_eq!(lines(&g).len(), boxes.len() - 1);

    let g = flat("treemap_chart([6, 6, 4, 3, 2, 2, 1])");
    let boxes = collect(&g, |n, _| if let Node2::Rectangle { min, max } = n { Some((*min, *max)) } else { None });
    let sizes: Vec<f64> = boxes.iter().map(|b| (b.1[0] - b.0[0]) * (b.1[1] - b.0[1]) / 0.618 * 24.0).collect();
    assert!(sizes.iter().zip([6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0]).all(|(a, b)| (a - b).abs() < 1e-9), "{sizes:?}");
    assert!(boxes.iter().all(|b| { let r = (b.1[0] - b.0[0]) / (b.1[1] - b.0[1]); (0.3..3.4).contains(&r) }));
    assert_eq!(collect(&flat("treemap_chart({a: {x: 1, y: 2}, b: 3})"), |n, _| matches!(n, Node2::Rectangle { .. }).then_some(())).len(), 3);
}

#[test]
fn tables_are_grids() {
    let grid = |s: &str| if let Graphic::Grid(g) = picture(s) { g } else { panic!("{s}") };
    let g = grid("table_form([[1, 2], [3]], {table_headings: [nil, [\"a\", \"b\"]]})");
    assert_eq!((g.columns, g.rows(), &g.cells[5]), (2, 3, &Cell::Empty));
    let g = grid("dataset([{n: 1, p: 2}, {n: 2, q: 3}])");
    assert_eq!((g.columns, g.rows(), g.framed), (3, 3, true));
    assert_eq!(g.cells[2], Cell::Value(Expr::string("q")));
    assert_eq!(g.cells[8], Cell::Value(Expr::int(3)));
}

#[test]
fn scenes_combine() {
    let Graphic::Grid(GraphicGrid { columns, cells, .. }) = picture("graphics_grid([[plot(|x| x, 0..1), graph_plot_3d([rule(1, 2)])], [musical_score([0]), geo_list_plot([[1, 2]])]])") else { panic!() };
    let kinds: Vec<_> = cells.iter().map(|c| if let Cell::Graphic(g) = c { std::mem::discriminant(&**g) } else { panic!() }).collect();
    assert!(columns == 2 && kinds.iter().enumerate().all(|(i, k)| !kinds[..i].contains(k)));
    // A curve over shading, in one frame that shows both.
    let g = flat("show(density_plot(|x, y| x*y, -1..1, -1..1), parametric_plot(|t| [2*cos(t), sin(t)], 0..2*pi))");
    assert!(g.nodes.len() == 2 && g.frame.x.range.unwrap()[1] >= 2.0);
    let g = solid("show([plot_3d(|x, y| 0, -1..1, -1..1, {plot_points: 4}), contour_plot_3d(|x, y, z| x**2 + y**2 + z**2 == 1, -2..2, -2..2, -2..2, {plot_points: 8})])");
    assert_eq!(meshes(&g).len(), 2);
    let Graphic::Geo(g) = picture("show(geo_list_plot([[1, 2]]), geo_graphics([blue, geo_disk([1, 2], 1000)]))") else { panic!() };
    assert_eq!(g.nodes.len(), 2);

    let mut env = Runtime::new();
    let e = env.run("manipulate(|a, b, c| plot(|x| sin(a*x + b), 0..1), 1..2 + 3, {range: 0..1, start: 1/2, step: 0.1, label: \"shift\"}, [red, blue])").unwrap().expr;
    let m = Manipulate::from_expr(env.env_mut(), &e).unwrap().unwrap();
    assert_eq!(m.controls.iter().map(|c| c.name.name()).collect::<Vec<_>>(), ["a", "b", "c"]);
    assert_eq!(m.controls[0].setting, Setting::Between { from: 1.0, to: 5.0, step: None });
    assert_eq!(env.env_mut().evaluate(&e), Ok(e.clone()), "a control panel stays what it is");
    let end = |g: Expr| if let Expr::Graphic(g) = g { if let Graphic::D2(g) = &*g { g.curves()[0].segs[0].points.last().unwrap()[1] } else { panic!() } } else { panic!("{g}") };
    assert!((end(m.at(env.env_mut(), &[]).unwrap()) - 1.5f64.sin()).abs() < 1e-9);
    assert!((end(m.at(env.env_mut(), &[Expr::Real(3.0), Expr::Real(0.0)]).unwrap()) - 3f64.sin()).abs() < 1e-9);
    // Its picture keeps the numbers of the texts by name.
    let e = env.run("k = 2\nmanipulate(|a| plot(|x| k*sin(a*x), 0..1), 1..5)").unwrap().expr;
    let m = Manipulate::from_expr(env.env_mut(), &e).unwrap().unwrap();
    assert!((end(env.with_values(|env| m.at(env, &[])).unwrap()) - 2.0 * 1f64.sin()).abs() < 1e-9);
}

#[test]
fn maps_follow_great_circles() {
    let at = |latitude, longitude| GeoPoint { latitude, longitude };
    let paths = great_circles(&[at(52.37, 4.9), at(35.68, 139.69), at(37.77, -122.42)]);
    // Tokyo to San Francisco crosses the date line.
    assert_eq!(paths.len(), 2);
    assert!(paths[0].last().unwrap().longitude == 180.0 && paths[1][0].longitude == -180.0);
    assert!(paths[0].iter().any(|p| p.latitude > 65.0), "the way from Amsterdam to Tokyo is over the north");
    assert!(paths.iter().flat_map(|p| p.windows(2)).all(|w| (w[1].longitude - w[0].longitude).abs() < 30.0));
    let poles = great_circles(&[at(0.0, 0.0), at(0.0, 180.0)]);
    assert!(poles.iter().flatten().any(|p| p.latitude > 89.0));

    let Graphic::Geo(g) = picture("geo_graphics([red, geo_marker(geo_position([52, 5]), \"home\"), thick, geo_path([[52, 5], [40, -74]]), geo_disk([0, 0], 5*u.km), geo_polygon([[0, 0], [0, 9], [9, 0]]), geo_position([1, 2])], {geo_range: [[0, -90], [80, 20]]})") else { panic!() };
    assert_eq!(g.nodes[0], GeoNode::Style(Directive::Color(Color::from_hex(0xFF0000))));
    assert!(matches!(&g.nodes[3], GeoNode::Path(p) if p.len() > 20 && p[0] == at(52.0, 5.0)));
    assert!(matches!(g.nodes[4], GeoNode::Disk { radius, .. } if radius == 5000.0));
    assert!(g.range.is_some() && matches!(g.nodes[6], GeoNode::Marker { .. }));
    let r = Runtime::new().run("geo_graphics(geo_marker(\"Atlantis\"))").unwrap();
    assert!(r.diagnostics.iter().any(|d| d.contains("Atlantis")), "{:?}", r.diagnostics);
}

#[test]
fn sound_shows_its_frequencies() {
    let Graphic::Audio(a) = picture("audio_plot(|t| sin(2*pi*440*t), 0..0.1, {sample_rate: 8*u.kHz})") else { panic!() };
    assert!(a.rate == 8000.0 && a.channels[0].len() == 800 && a.view == AudioView::Waveform);
    assert!((a.channels[0][5] - (std::f64::consts::TAU * 440.0 * 5.0 / 8000.0).sin()).abs() < 1e-12);

    // A sine of size 1/2 in the middle of a bin gives its size there, and next to nothing two bins away.
    let tone: Vec<f64> = (0..1024).map(|i| 0.5 * (std::f64::consts::TAU * 32.0 * f64::from(i) / 256.0).sin()).collect();
    let frames = short_time_spectrum(&tone, 256, 64);
    assert_eq!((frames.len(), frames[0].len()), (13, 128));
    assert!(frames.iter().all(|f| (f[32] - 0.5).abs() < 1e-9 && f[34] < 1e-9 && f[10] < 1e-9));

    let g = flat("spectrogram(|t| sin(2*pi*1000*t), 0..1, {sample_rate: 8000})");
    let r = raster(&g);
    let rows = r.values.len() / r.columns;
    let loudest = (0..rows).max_by(|a, b| r.values[a * r.columns + r.columns / 2].total_cmp(&r.values[b * r.columns + r.columns / 2])).unwrap();
    let hertz = r.min[1] + (r.max[1] - r.min[1]) * (loudest as f64 + 0.5) / rows as f64;
    assert!((hertz - 1000.0).abs() <= 8000.0 / 128.0, "{hertz}");
    assert!(r.values.iter().all(|v| (-90.0..=0.0).contains(v)));
    // Of a sound that is a picture already.
    assert!(matches!(picture("spectrogram(audio_plot(table(|k| sin(k), 1..=500)))"), Graphic::D2(_)));
}

#[test]
fn notes_stand_on_staves() {
    let score = |s: &str| if let Graphic::Score(g) = picture(s) { g } else { panic!("{s}") };
    let g = score("musical_score([0, \"F#3\", [0, 4, 7], nil, rule(7, 2), sound_note(\"Bb4\", 1/2)], {tempo: 90})");
    let notes: Vec<(&[i32], f64, f64)> = g.notes.iter().map(|n| (&n.pitches[..], n.start, n.beats)).collect();
    assert_eq!(notes, [(&[0][..], 0.0, 1.0), (&[-6], 1.0, 1.0), (&[0, 4, 7], 2.0, 1.0), (&[], 3.0, 1.0), (&[7], 4.0, 2.0), (&[10], 6.0, 0.5)]);
    assert_eq!(g.tempo, 90.0);
    assert_eq!(score("musical_score([60, 64, [60, 67]], {midi: true, note_duration: 1/4})").notes[2].pitches, [0, 7]);
    assert_eq!(score("sound([sound_note(\"C4\"), sound_note(\"C5\", 2)])").notes[1].pitches, [12]);
}

#[test]
fn what_cannot_be_drawn_says_why() {
    for (source, why) in [
        ("contour_plot(|x, y| a*x, 0..1, 0..1)", "`a`"),
        ("density_plot(|x, y| sqrt(-1 - x**2), 0..1, 0..1)", "no real value"),
        ("plot_3d(|x| x, 0..1)", "2 ranges"),
        ("parametric_plot(|t| t, 0..1)", "2 functions"),
        ("list_plot([])", "no data"),
        ("array_plot([[1, 2], [3]])", "one length"),
        ("pie_chart([1, -1])", "parts of a whole"),
        ("graph_plot([rule(1, 2)], {colour: red})", "`colour`"),
        ("contour_plot_3d(|x, y, z| x**2 == -1, 0..1, 0..1, 0..1)", "no surface"),
        ("plot(|x| x, 0..1, {filling: [[3, \"axis\"]]})", "1 curves"),
        ("manipulate(|a| a, 2..1)", "no control"),
        ("musical_score([0.5])", "pitch"),
    ] {
        let r = Runtime::new().run(source).unwrap();
        assert!(!matches!(r.expr, Expr::Graphic(_)) && r.diagnostics.iter().any(|d| d.contains(why)), "{source}: {:?} {:?}", r.expr.head(), r.diagnostics);
    }
    // A stopped evaluation is an error, not half a picture.
    let mut env = Runtime::new();
    env.env_mut().fuel_limit = 20_000;
    let error = env.run("density_plot(|x, y| sin(x*y), 0..1, 0..1)").unwrap_err();
    assert!(error.is_stop() && error.to_string().contains("budget"), "{error}");
    assert_eq!(Axis::default().ticks, None);
}

#[test]
fn options_are_objects_and_primitives_have_styles() {
    let mut env = Runtime::new();
    env.run("grow = |x| x*exp(-x)\nsigma = 0.5").unwrap();
    let mut draw = |source: &str| match env.run(source).unwrap_or_else(|e| panic!("{source}: {e}")) {
        r if r.diagnostics.is_empty() => if let Expr::Graphic(g) = r.expr { (*g).clone() } else { panic!("{source}: {}", r.expr) },
        r => panic!("{source}: {:?}", r.diagnostics),
    };
    let Graphic::D2(g) = draw("plot([|x| exp(x), grow], -3..12, {range: -3..12, grid: true, aspect: 0.45, colors: [#4cc9f0, #ff6b6b], width: 2, title: \"growth\"})") else { panic!() };
    assert_eq!((g.curves().len(), g.frame.grid, g.frame.y.range), (2, true, Some([-3.0, 12.0])));
    let mut colors = Vec::new();
    g.walk(&mut |n, s| if let Node2::Curve(_) = n { colors.push(s.color.unwrap().to_bytes()) });
    assert_eq!(colors, [[0x4C, 0xC9, 0xF0, 255], [0xFF, 0x6B, 0x6B, 255]]);
    let Graphic::D3(g) = draw("show(complex_plot_3d(|s| zeta(s), (0.1 + 10*i)..(0.9 + 20*i), {points: [12, 36], mesh: [[0.5], []]}), {box_ratios: [1.1, 2.2, 0.7], view_point: [2.3, -1.3, 1.45], axes: true, axes_label: [\"σ\", \"t\", \"|ζ|\"]})") else { panic!() };
    assert_eq!((g.frame.box_ratios, g.frame.view_point), (Some([1.1, 2.2, 0.7]), [2.3, -1.3, 1.45]));
    draw("stream_plot(|x, y| [y, -x], -1..1, -1..1, {stream_points: 14, stream_style: #ffffff})");
    draw("spectrogram(|t| sin(900*t), 0..1, {sample_rate: 8000})");
    let flat = "show([line([[0, 0], [1, 1]], {color: #ffc83d, width: 2, opacity: 0.22}), arrow([0, 0], [1, 2]), arrow([[0, 0], [1, 2]], {color: red}), circle([0, 0], 1, {color: blue}), \
        disk([0, 0], 0.1, {fill: #4cc9f0, edge: white}), polygon([[0, 0], [1, 0], [0, 1]], {opacity: 0.5}), point([1, 2], {size: 6}), points([[1, 2], [3, 4]]), text(\"a\", [1, 1], {font_size: 14}), \
        locator(\"p\", [1, sigma])], {axes: true, grid: true})";
    let Graphic::D2(g) = draw(flat) else { panic!() };
    let mut line = None;
    g.walk(&mut |n, s| if let (Node2::Line(_), None) = (n, &line) { line = Some((s.color.unwrap().to_bytes()[..3].to_vec(), s.opacity)) });
    assert_eq!(line, Some((vec![0xFF, 0xC8, 0x3D], 0.22)));
    let solid = "show([sphere([0, 0, 0], 1, {color: #ff6b6b}), cylinder([0, 0, 0], [0, 0, 1], 0.2), tube([[0, 0, 0], [1, 1, 1]], 0.1, {color: green}), cuboid([0, 0, 0], [1, 1, 1], {opacity: 0.3})])";
    assert!(matches!(draw(solid), Graphic::D3(_)));
    assert!(matches!(draw("graphics_row([graphics([disk([0, 0], 1)]), graphics_3d([sphere()])])"), Graphic::Grid(_)));
}
