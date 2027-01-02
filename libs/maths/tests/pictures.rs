//! Pictures: scenes as terms, plots that know their gaps, and formulas a reader can point into.

use makepad_latex_math::{layout, MathStyle};
use makepad_maths_core::graphics::{plots, Color, CurveRun, Directive, Gap, Graphic, Graphic2D, Node2};
use makepad_maths_core::syntax::{self, typeset, OccId};
use makepad_maths_core::{expr::numeric::NumProg, Expr, Runtime, SymId};

fn picture(env: &mut Runtime, source: &str) -> Graphic {
    match env.value_of(source) {
        Ok(Expr::Graphic(g)) => (*g).clone(),
        other => panic!("{source}: {other:?}"),
    }
}

fn flat(source: &str) -> Graphic2D {
    match picture(&mut Runtime::new(), source) {
        Graphic::D2(g) => g,
        other => panic!("{source}: {other:?}"),
    }
}

fn curve(source: &str) -> CurveRun {
    flat(source).curves().remove(0)
}

#[test]
fn a_picture_is_a_term() {
    let mut env = Runtime::new();
    env.run("g = graphics([red, point([1, 2]), [thick, green, disk([3, 4])], line([[0, 0], [1, 1]])], {axes: true})").unwrap();
    let blue = picture(&mut env, "g").to_expr().replace_sym(SymId::new("Red"), &Expr::sym("Blue"));
    let Ok(Graphic::D2(new)) = Graphic::from_expr(&blue) else { panic!("{blue}") };
    assert_eq!(new.nodes[0], Node2::Style(Directive::Color(Color::from_hex(0x0000FF))));
    assert!(new.frame.axes);
    // Each colour holds to the end of its own list.
    let mut colors = Vec::new();
    new.walk(&mut |node, style| colors.push((matches!(node, Node2::Disk(_)), style.color.and_then(|c| c.to_expr().as_sym()).unwrap().name())));
    assert_eq!(colors, [(false, "Blue"), (true, "Green"), (false, "Blue")]);
}

#[test]
fn pictures_are_the_expressions_that_write_them() {
    let sources = [
        "graphics([hue(0.3), dashed, circle(), disk([1, 2], [3, 1], [0, pi]), rectangle(), text(\"a\", [1, 1], [-1, 0]), locator(\"p\", [1, 2]), edge_form(red), opacity(0.5)], {plot_range: [[0, 1], \"automatic\"], axes_label: [x, y**2], aspect: 1/2, plot_label: \"t\"})",
        "graphics([bezier_curve([[0, 0], [1, 1], [2, 1], [3, 0]]), arrow([[0, 0], [1, 1]]), inset(graphics(disk()), [1, 1], 2), raster([[1, 2], [3, 4]], [[0, 0], [1, 1]], [1, 4], \"Viridis\")])",
        "graphics_3d([sphere(), cuboid([0, 0, 0], [1, 2, 3]), tube([[0, 0, 0], [1, 1, 1]], 0.1), cylinder([[0, 0, 0], [0, 0, 1]], 2), point([1, 2, 3])], {boxed: false, view_point: [1, 2, 3]})",
        "graphics_grid([[graphics(disk()), x**2], [graphics(circle())]], {frame: true})",
        "graphics_row([graphics(disk()), graphics(circle())])",
        "graphics_column([graphics(disk()), graphics(circle())], {plot_label: q})",
        "geo_graphics([red, geo_marker(geo_position([52, 5]), \"home\"), geo_path([geo_position([52, 5]), geo_position([-33, 151])]), geo_disk([0, 0], 5*u.km)])",
        "geo_graphics([geo_path([[52, 5], [40, -74]], {color: red, width: 2})])",
        "sound([sound_note(0), sound_note([0, 4, 7], 2), sound_note(nil, 1/2), sound_note(12, [8, 9])], {tempo: 90})",
        "audio([[0, 0.5, -0.5], [1, 0, 1]], {sample_rate: 48000, view: \"Spectrogram\"})",
        "plot(|x| [sin(x), 1/x], -1..1, {plot_style: [thick, dashed], plot_legends: \"Expressions\"})",
        "show(plot(|x| x, 0..1), graphics(point([2, 5])), {plot_label: \"both\"})",
    ];
    let mut env = Runtime::new();
    for source in sources {
        let g = picture(&mut env, source);
        assert_eq!(Graphic::from_expr(&g.to_expr()).as_ref(), Ok(&g), "{source}");
        assert_eq!(env.env_mut().evaluate(&g.to_expr()), Ok(Expr::from(g)), "{source}");
    }
    let Graphic::Score(score) = picture(&mut env, sources[8]) else { panic!() };
    assert_eq!(score.notes.iter().map(|n| (n.pitches.len(), n.start)).collect::<Vec<_>>(), [(1, 0.0), (3, 1.0), (0, 3.0), (1, 8.0)]);
    let Graphic::D2(both) = picture(&mut env, sources[11]) else { panic!() };
    assert!(both.view()[0][1] >= 2.0 && both.view()[1][1] >= 5.0);
    // What is not finished or no picture stays as it is, with the reason.
    for (source, why) in [("graphics(disk([p, 0], 1))", "`p`"), ("graphics([sin(y)])", "sin(y)"), ("graphics(disk(), {colour: 1})", "`colour`"), ("plot(|x| a*x, 0..1)", "`a`")] {
        let r = env.run(source).unwrap();
        assert!(!matches!(r.expr, Expr::Graphic(_)) && r.diagnostics.iter().any(|d| d.contains(why)), "{source}: {:?}", r.diagnostics);
    }
}

#[test]
fn a_plot_shows_the_missing_point() {
    let mut env = Runtime::new();
    let f = env.run("(x**2 - a**2)/(x - a)").unwrap().expr;
    let program = NumProg::compile(&[f], &[SymId::new("x"), SymId::new("a")]).unwrap();
    // The hole moves with the slider, and nothing is compiled again.
    for a in [-1.3, 0.0, 0.1, 1.0, 2.0 / 3.0, 2.75] {
        let run = plots::curve(&program, &[a], [-3.0, 3.0]).run;
        let [Gap::Hole { at }] = run.gaps[..] else { panic!("a = {a}: {:?}", run.gaps) };
        assert!((at[0] - a).abs() < 1e-15 && (at[1] - 2.0 * a).abs() < 1e-9, "a = {a}: {at:?}");
        assert_eq!(run.segs.len(), 2);
        assert!(run.segs.iter().flat_map(|s| &s.points).all(|p| (p[1] - p[0] - a).abs() < 1e-6));
    }
    env.run("a = 1").unwrap();
    let Graphic::D2(g) = picture(&mut env, "plot(|x| (x**2 - a**2)/(x - a), -3..3)") else { panic!() };
    assert!(matches!(g.curves()[0].gaps[..], [Gap::Hole { at }] if at[0] == 1.0 && (at[1] - 2.0).abs() < 1e-9));
}

#[test]
fn a_curve_breaks_where_its_function_does() {
    let gaps = |s: &str| curve(s).gaps;
    assert_eq!(gaps("plot(|x| 1/x, -1..1)"), [Gap::Pole { x: 0.0 }]);
    assert_eq!(gaps("plot(|x| 1/(x - 1)**2, 0..3)"), [Gap::Pole { x: 1.0 }]);
    assert_eq!(gaps("plot(|x| ln(x), -1..1)"), [Gap::Pole { x: 0.0 }]);
    assert_eq!(gaps("plot(|x| tan(x), 0..7)").len(), 2);
    assert_eq!(gaps("plot(|x| sin(x)*exp(-x**2), -4..4)"), []);
    assert_eq!(gaps("plot(|x| abs(x), -1..1)"), []);
    assert!(matches!(gaps("plot(|x| sin(x)/x, -9..9)")[..], [Gap::Hole { at }] if at[0] == 0.0 && (at[1] - 1.0).abs() < 1e-6));
    let hole = gaps("plot(|x| (1 - cos(x))/x**2, -9..9)");
    assert!(matches!(hole[..], [Gap::Hole { at }] if at[0].abs() < 1e-6 && (at[1] - 0.5).abs() < 1e-4), "{hole:?}");
    assert_eq!(gaps("plot(|x| piecewise([[sin(x)/x, x != 0]], 1), -9..9)"), []);
    let floor = gaps("plot(|x| floor(x), 0.5..2.5)");
    assert_eq!(floor, [
        Gap::Jump { x: 1.0, left: 0.0, right: 1.0 }, Gap::Filled { at: [1.0, 1.0] },
        Gap::Jump { x: 2.0, left: 1.0, right: 2.0 }, Gap::Filled { at: [2.0, 2.0] },
    ]);
    let step = gaps("plot(|x| when(x < 1, x**2, 3), 0..2)");
    assert!(matches!(step[..], [Gap::Jump { x, left, right }, Gap::Filled { at }] if x == 1.0 && (left - 1.0).abs() < 1e-9 && right == 3.0 && at == [1.0, 3.0]), "{step:?}");
    let single = gaps("plot(|x| piecewise([[5, x == 1]], x), 0..2)");
    assert!(matches!(single[..], [Gap::Hole { at }, Gap::Filled { at: own }] if (at[1] - 1.0).abs() < 1e-9 && own == [1.0, 5.0]), "{single:?}");
    // Without operations to look at, the values themselves show a jump.
    let run = plots::curve_of(&mut |x| if x < 0.3 { 0.0 } else { 1.0 }, [0.0, 1.0]).run;
    assert_eq!(run.gaps, [Gap::Jump { x: 0.3, left: 0.0, right: 1.0 }, Gap::Filled { at: [0.3, 1.0] }]);
}

#[test]
fn a_curve_bends_with_its_function() {
    // The domain ends where the root does, to the last digit.
    let root = curve("plot(|x| sqrt(x - 1/3), 0..1)");
    assert!(root.segs.len() == 1 && (root.segs[0].points[0][0] - 1.0 / 3.0).abs() < 1e-15);
    let mut env = Runtime::new();
    for source in ["sin(30*x)", "exp(-200*(x - 0.37)**2)", "sqrt(abs(x))"] {
        let f = env.run(source).unwrap().expr;
        let program = NumProg::compile(&[f], &[SymId::new("x")]).unwrap();
        let run = plots::curve(&program, &[], [-1.0, 1.0]).run;
        let points = &run.segs[0].points;
        assert!(run.segs.len() == 1 && points.len() < 4000, "{source}: {}", points.len());
        for w in points.windows(2) {
            assert!(w[0][0] < w[1][0], "{source}");
            let x = (w[0][0] + w[1][0]) / 2.0;
            let off = program.eval::<f64>(&[x]) - (w[0][1] + w[1][1]) / 2.0;
            assert!(off.abs() < 0.01, "{source} at {x}: {off}");
        }
    }
    // A pole does not flatten the rest of the curve.
    let view = flat("plot(|x| 1/x, -1..1)").view();
    assert!(view[1][1] < 100.0 && view[1][1] > 5.0, "{view:?}");
    // A solution of a differential equation plots too.
    let g = flat("let y = ndsolve(|t, y| -y, 1, 0..2)\nplot(|t| y(t), 0..2)");
    let last = *g.curves()[0].segs[0].points.last().unwrap();
    assert!((last[1] - (-2f64).exp()).abs() < 1e-6, "{last:?}");
}

#[test]
fn a_name_of_several_letters_stands_apart_from_its_factors() {
    let set = |source: &str| typeset::latex(&typeset::syntax(&syntax::parse(source).unwrap()));
    assert_eq!(set("speed*x"), r"\text{speed}\,x");
    assert!(set("x*sigma").matches("\\,").count() == 0 && set("2*rate*t").matches("\\,").count() == 2, "{} {}", set("x*sigma"), set("2*rate*t"));
}

#[test]
fn numbers_in_a_formula_are_found_by_point() {
    let font: &[u8] = include_bytes!("../../latex_math/fonts/NewCMMath-Regular.otf");
    for source in ["2.50*x**2 + sin(0.1*x)/3", "sqrt(7) == [1, 22]", "integrate(|x| x**2, 0..1)", "f = |x| 1/(1 + 4*x)", "convert(9.81*u.m/u.s**2, u.ft/u.s**2)"] {
        let syntax = syntax::parse(source).unwrap();
        let nodes = typeset::syntax(&syntax);
        let out = layout(&nodes, font, 24.0, MathStyle::Display).unwrap();
        for number in syntax.numbers() {
            let part = out.part_named(&number.occ.part_name()).unwrap_or_else(|| panic!("{source}: {}", syntax.text(number)));
            let b = out.part_bounds(part as u32).unwrap();
            let (x, y) = (b.x + b.width / 2.0, b.y + b.height / 2.0);
            let hit = out.hit_test_part(x.into(), y.into()).unwrap();
            assert_eq!(out.parts[hit].ids.last(), Some(&number.occ.part_name()), "{source}: {}", syntax.text(number));
            // The part leads back to the text it came from.
            let occ = OccId::from_part_name(&number.occ.part_name()).unwrap();
            assert_eq!(syntax.root.find(occ).unwrap().span, number.span);
            assert!(syntax.splice(occ, "5").unwrap().len() < source.len() + 2);
        }
    }
}
