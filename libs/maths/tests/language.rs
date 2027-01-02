//! What a reader types and what they get, a line each.

use makepad_maths_core::expr::numeric::{to_complex, to_real};
use makepad_maths_core::syntax::printer::to_latex;
use makepad_maths_core::{Evidence, Expr, MathsError, Runtime};

/// Runs each input in one session and compares the printed result; every mismatch is reported.
fn check(cases: &[(&str, &str)]) {
    let mut r = Runtime::new();
    let mut wrong = String::new();
    for (input, expected) in cases {
        let got = match r.run(input) {
            Ok(r) if r.diagnostics.is_empty() => r.expr.to_string(),
            Ok(r) => format!("{} ({})", r.expr, r.diagnostics.join("; ")),
            Err(e) => format!("error: {e}"),
        };
        if got != *expected {
            wrong += &format!("\n{input}\n     got {got}\n  wanted {expected}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn what_is_exact_stays_exact() {
    check(&[
        ("1 + 2*3", "7"),
        ("sin(pi/6)", "1/2"),
        ("exp(i*pi) + 1", "0"),
        ("2*x + 3*x", "5*x"),
        ("x**2*y / x", "x*y"),
        ("rat(1, 10) + rat(2, 10)", "3/10"),
        ("q(1, 3) + q(1, 6)", "1/2"),
        ("sqrt(16) + 3**2", "13"),
        ("fn f(x) { x**2 + 1 }\nf(3)", "10"),
        ("g = |x| 2*x\ng(5)", "10"),
        ("f(a + 1)", "(a + 1)**2 + 1"),
        ("(|a, b| a + b)(3, 4)", "7"),
        ("[1, 2, 3][1]", "2"),
        ("[1, 2, 3][-1]", "3"),
        ("a*(b + 1)", "a*(b + 1)"),
        ("2 > 1 && 3 <= 3", "true"),
        ("(1 < x < 3).eval({x: 2})", "true"),
        ("1 < x < 3", "1 < x && x < 3"),
        ("x < y || !(x == 1)", "x < y || x != 1"),
        ("factorial(5)", "120"),
        ("2**100", "1267650600228229401496703205376"),
        ("1267650600228229401496703205376/2**99", "2"),
        ("sqrt(8)", "2*sqrt(2)"),
        ("sqrt(-4)", "2*i"),
        ("(1 + i)**2", "(i + 1)**2"),
        ("(-x)**2 + -x**2", "0"),
        ("n(pi)", "3.141592653589793"),
        ("pi.n()", "3.141592653589793"),
        ("exp(0) + ln(e) + log(e)", "3"),
        ("n + 1", "n + 1"),
        ("(3 + 4*i).abs + (3 + 4*i).re + complex(1, 2).im + arg(-1)", "pi + 10"),
        ("(3 + 4*i).conj", "-4*i + 3"),
        ("0.25", "0.25"),
        ("0.25*x", "x/4"),
        ("7 % 3 + modulo(8, 3)", "3"),
    ]);
}

#[test]
fn programs_work_on_exact_values() {
    check(&[
        ("chop(n([1 + 0.5**50*i, [0.5**50, 2*i], 0.01]))", "[1, [0, 2.0*i], 1/100]"),
        ("chop(n(pi/1000), 0.1)", "0"),
        ("dot([[1, 2], [3, 4]], [1, 1]) - dot([1, 0], [[0, 1], [1, 0]], [[2, 0], [0, 3]])", "[3, 4]"),
        ("dot(m, k**2)*2", "2*dot(m, k**2)"),
        ("table(|i| i**2, 1..=5)", "[1, 4, 9, 16, 25]"),
        ("table(|i, j| i*j, 1..=2, 1..=3)", "[[1, 2, 3], [2, 4, 6]]"),
        ("nest_list(|x| 2*x, 1, 5)", "[1, 2, 4, 8, 16, 32]"),
        ("nest(|x| 1/(1 + x), x, 2)", "1/(1 + 1/(x + 1))"),
        ("fold(1..=10, 0, |a, b| a + b)", "55"),
        ("fold_list([2, 3, 4], 1, |a, b| a*b)", "[1, 2, 6, 24]"),
        ("map([a, b], |x| x**2)", "[a**2, b**2]"),
        ("[a, b].map(|x| x**2)", "[a**2, b**2]"),
        ("sin([0, pi/2])", "[0, 1]"),
        ("total([1, 2, 3])", "6"),
        ("select(1..=10, is_even)", "[2, 4, 6, 8, 10]"),
        ("select(1..=10, |k| k > 7)", "[8, 9, 10]"),
        ("total([1, 2, 3]) + length([4, 5])", "8"),
        ("transpose([[1, 2], [3, 4]])", "[[1, 3], [2, 4]]"),
        ("reverse(sort([3, 1, 2]))", "[3, 2, 1]"),
        ("[take([1, 2, 3], 2), take([1, 2, 3], -2), take([1, 2, 3], [2, 3]), drop([1, 2, 3], 1)]", "[[1, 2], [2, 3], [2, 3], [2, 3]]"),
        ("let steps = |p| p[0] + 2*p[1]\nsteps([3, 4])", "11"),
        ("diff(u**2, u)", "2*u"),
        ("let rows = table(|i, j| i*j, 1..=2, 1..=100).map(|r| r)\n[length(rows), total(rows[1]), rat(rows[1][2], 4)]", "[2, 10100, 3/2]"),
        ("partition(range(1, 6), 2)", "[[1, 2], [3, 4], [5, 6]]"),
        ("tally([a, b, a])", "[[a, 2], [b, 1]]"),
        ("[first([a, b]), last([a, b])]", "[a, b]"),
        ("[1, 2, 3] + 1", "[2, 3, 4]"),
        ("2*[a, b] + [1, 2]", "[2*a + 1, 2*b + 2]"),
        ("{a: 1, b: 2}.b", "2"),
        ("keys({x: 1, y: 2})", "[\"x\", \"y\"]"),
        ("let s = 0\nfor k in 1..=10 { s = s + k }\ns", "55"),
        ("let s = 0\nfor k in 1..=4 { s += rat(1, k) }\ns", "25/12"),
        ("if 1 > 2 { a } else { b }", "b"),
        ("if sqrt(2) < 3/2 { \"below\" } else { \"above\" }", "\"below\""),
        ("when(x > 0, a, b)", "when(x > 0, a, b)"),
        ("match 3 {\n    1 => p\n    3 => whole\n    _ => other\n}", "whole"),
        ("fn fib(k) { if k < 2 { k } else { fib(k - 1) + fib(k - 2) } }\nfib(15)", "610"),
        ("accumulate([1, 2, 3])", "[1, 3, 6]"),
        ("differences([1, 4, 9])", "[3, 5]"),
        ("union([2, 1, 2], [3])", "[1, 2, 3]"),
        ("complement([1, 2, 3], [2])", "[1, 3]"),
        ("flatten([1, [2, [3]]])", "[1, 2, 3]"),
        ("sort_by([-3, 1, 2], abs)", "[1, 2, -3]"),
        ("subdivide(0, 1, 4)", "[0, 1/4, 1/2, 3/4, 1]"),
        ("linspace(0, 1, 5)", "[0, 1/4, 1/2, 3/4, 1]"),
        ("range(0, 1, 0.25)", "[0, 1/4, 1/2, 3/4, 1]"),
        ("(a + b + c).eval({b: 2})", "a + c + 2"),
        ("(x**2 + y**2).eval({x: 1, y: 2})", "5"),
        ("func(\"f\", x)", "f(x)"),
        ("sym(\"alpha\") + 1", "alpha + 1"),
        ("syms(\"p\", \"r\")", "[p, r]"),
        ("x**2 == x**2", "true"),
    ]);
}

#[test]
fn units_convert_exactly() {
    check(&[
        ("(3*u.ft + 4*u.in).to(\"cm\")", "qty(101.6, \"cm\")"),
        ("qty(100, \"°C\").to(\"°F\") == qty(212, \"°F\")", "true"),
        ("convert(qty(100, \"°C\"), \"°F\")", "qty(212, \"°F\")"),
        ("convert(qty(20, \"dBm\"), \"mW\") == 100*u.mW", "true"),
        ("v = 120*u.km/u.h\nconvert(v, \"m/s\")", "qty(33.333333333333336, \"m/s\")"),
        ("5*u.kg * 2*u.m/u.s**2", "qty(10, \"N\")"),
        ("3*u.m + 5*u.s", "error: cannot add: m [length] and s [time] have different dimensions"),
        ("quantity_magnitude(convert(90*u.deg, \"arcmin\"))", "5400"),
        ("sin(30*u.deg)", "1/2"),
        ("u.c == qty(299792458, \"m/s\")", "true"),
        ("qty(9.81, \"m/s^2\")*2*u.s", "qty(19.62, \"m/s\")"),
    ]);
    let mut r = Runtime::new();
    let mut number = |s: &str| to_real(&r.value_of(s).unwrap()).unwrap();
    assert!((number("quantity_magnitude(convert(120*u.km/u.h, \"mph\"))") - 74.56454306848008).abs() < 1e-12);
    assert!((number("r = convert(2*u.G*u.M_earth/u.c**2, \"mm\")\nquantity_magnitude(r)") - 8.87).abs() < 0.01);
    let current = r.value_of("convert(interval(9.9, 10.1)*u.V / (interval(215, 225)*u.ohm), \"mA\")").unwrap();
    let Expr::Quantity(q) = current else { panic!("{current}") };
    let bounds = q.value.to_interval();
    assert!(bounds.lo() <= 9900.0 / 225.0 && bounds.hi() >= 10100.0 / 215.0 && bounds.width() < 2.98, "{bounds}");
}

#[test]
fn forms_of_an_expression() {
    check(&[
        ("expand((x + y)**3)", "x**3 + 3*x**2*y + 3*x*y**2 + y**3"),
        ("((x + 1)**2).expand()", "x**2 + 2*x + 1"),
        ("factor(x**4 - 1)", "(x - 1)*(x + 1)*(x**2 + 1)"),
        ("(x**2 - y**2).factor()", "(x + y)*(x - y)"),
        ("factor(x**3 + 3*x**2*y + 3*x*y**2 + y**3)", "(x + y)**3"),
        ("together(1/x + 1/y)", "(x + y)/(x*y)"),
        ("apart(1/(x**2 - 1), x)", "1/(2*(x - 1)) - 1/(2*(x + 1))"),
        ("collect(x*y + x*z + 1, x)", "x*(y + z) + 1"),
        ("(sin(x)**2 + cos(x)**2).simplify()", "1"),
        ("simplify(sqrt(x**2), x > 0)", "x"),
        ("trig_expand(sin(a + b))", "cos(b)*sin(a) + cos(a)*sin(b)"),
        ("trig_reduce(2*sin(x)*cos(x))", "sin(2*x)"),
        ("power_expand(ln(a*b))", "ln(a) + ln(b)"),
        ("complex_expand((x + i*y)**2)", "2*i*x*y + x**2 - y**2"),
        ("(x**2/2).tex()", "\"\\\\frac{x^{2}}{2}\""),
    ]);
}

#[test]
fn calculus() {
    check(&[
        ("diff(x**3, x)", "3*x**2"),
        ("diff(|x| x**3)", "|x| 3*x**2"),
        ("diff(|x| x**3)(2)", "12"),
        ("diff(sin(x**2), x)", "2*x*cos(x**2)"),
        ("diff(x**x, x)", "x**x*(ln(x) + 1)"),
        ("diff(x**5, x, 2)", "20*x**3"),
        ("diff(func(\"f\", x), x)", "derivative(f, 1)(x)"),
        ("grad(x**2*y, [x, y])", "[2*x*y, x**2]"),
        ("curl([-y, x], [x, y])", "2"),
        ("laplacian(x**2 + y**2, [x, y])", "4"),
        ("normal(series(|x| exp(x), 0, 3))", "x**3/6 + x**2/2 + x + 1"),
        ("normal(series(1/sin(x), x, 0, 1))", "x/6 + 1/x"),
        ("limit(|x| sin(x)/x, 0)", "1"),
        ("limit(|n| (1 + 1/n)**n, inf)", "e"),
        ("limit((x**2 - 4)/(x - 2), x, 2)", "4"),
        ("limit(|x| x*ln(x), 0, \"from_above\")", "0"),
        ("limit(|x| abs(x)/x, 0, \"from_above\")", "limit(|x| abs(x)/x, 0, \"from_above\") (no limit of abs(x)/x was found at 0)"),
        ("limit(|x| (3*x**2 + 1)/(2*x**2 - x), inf)", "3/2"),
        ("limit(|x| sin(x)/x, inf)", "0"),
        ("limit(|x| x**10*exp(-x), inf)", "0"),
        ("limit(|x| sqrt(x**2 + x) - x, inf)", "1/2"),
        ("sum(|k| k, 1..=100)", "5050"),
        ("sum(|k| k, 1..101)", "5050"),
        ("sum(|k| k**2, 1..=n)", "n*(n + 1)*(2*n + 1)/6"),
        ("sum(|k| 1/k**2, 1..=inf)", "pi**2/6"),
        ("sum(|k| 2**-k, 0..=inf)", "2"),
        ("sum(|k| 1/(k*(k + 1)), 1..=n)", "n/(n + 1)"),
        ("sum(|k| x**k/factorial(k), 0..=inf)", "e**x"),
        ("product(|k| k, 1..=5)", "120"),
    ]);
}

#[test]
fn integrals() {
    check(&[
        ("integrate(x**2, x)", "x**3/3"),
        ("integrate(|x| x**2)", "|x| x**3/3"),
        ("integrate(1/x, x)", "ln(x)"),
        ("integrate(x*e**x, x)", "e**x*(x - 1)"),
        ("integrate(2*x*cos(x**2), x)", "sin(x**2)"),
        ("integrate(ln(x), x)", "x*(ln(x) - 1)"),
        ("integrate(1/(x**2 + 1), x)", "atan(x)"),
        ("integrate(|x| sin(x)**2, 0..pi)", "pi/2"),
        ("integrate(|x| x**2, 0..1)", "1/3"),
        ("integrate(|x| exp(-x**2), -inf..inf)", "sqrt(pi)"),
        ("integrate(|x| 1/(1 + x**2), 0..inf)", "pi/2"),
        ("integrate(|x, y| x*y, 0..1, 0..1)", "1/4"),
        ("integrate(|x| 1/x, -1..1)", "integrate(|x| 1/x, -1..1) (the integral of 1/x from -1 to 1 does not converge)"),
        ("integrate(sin(sin(x)), x)", "integrate(sin(sin(x)), x) (no antiderivative of sin(sin(x)) was found)"),
    ]);
    let mut r = Runtime::new();
    // Each of these is checked by differentiation inside; here that a closed form comes out at all.
    for f in [
        "1/(x**2 - 1)", "x/(x**2 + 2*x + 5)", "1/(x**2 + 1)**2", "(x**3 + 1)/(x*(x - 1)**2)", "exp(2*x)*sin(3*x)", "x**2*sin(x)", "sin(x)**3*cos(x)**2", "x*ln(x)**2", "atan(x)", "x*atan(x)",
        "sqrt(1 - x**2)", "1/sqrt(x**2 + 4)", "x*sqrt(x + 1)", "tan(x)", "1/(2 + cos(x))", "ln(x)/x", "exp(x)/(1 + exp(x))", "x*exp(-a*x)", "1/(a**2 + x**2)", "sin(a*x)*cos(b*x)", "x**3*exp(x**2)",
    ] {
        let r = r.run(&format!("integrate({f}, x)")).unwrap();
        assert!(r.expr.args_of("Integrate").is_none() && r.diagnostics.is_empty(), "{f}: {} {:?}", r.expr, r.diagnostics);
    }
}

#[test]
fn equations() {
    check(&[
        ("solve(x**2 == 4, x)", "[-2, 2]"),
        ("solve(|x| x**2 == 4)", "[-2, 2]"),
        ("solve(a*x + b == 0, x)", "[-b/a]"),
        ("solve(x**2 - 2, x)", "[-sqrt(2), sqrt(2)]"),
        ("solve(x**3 - 6*x**2 + 11*x - 6 == 0, x)", "[1, 2, 3]"),
        ("solve([x + y == 3, x - y == 1], [x, y])", "[{x: 2, y: 1}]"),
        ("solve([a*x + y == 1, x + y == 2], [x, y])", "[{x: -1/(a - 1), y: (2*a - 1)/(a - 1)}]"),
        ("solve([x + y == 1, x + y == 2], [x, y])", "[]"),
        ("solve(exp(x) == 5, x)", "[ln(5)]"),
        ("solve(ln(x) == 2, x)", "[e**2]"),
        ("solve(sqrt(x + 2) == x, x)", "[2]"),
        ("solve([x**2 + y**2 == 25, y == x + 1], [x, y])", "[{x: -4, y: -3}, {x: 3, y: 4}]"),
        ("solve(1/x == 0, x)", "[]"),
        ("nsolve(x**2 + 1 == 0, x)", "[-1.0*i, 1.0*i]"),
        ("find_minimum(|x| (x - 1)**2, 0).at", "1"),
        ("find_minimum(|x| (x - 1)**2, 0)", "{value: 0, at: 1}"),
    ]);
    let mut r = Runtime::new();
    let real = |e: &Expr| to_complex(e).unwrap_or_else(|| panic!("no number: {e}"));
    for f in ["x**3 + x + 1", "x**3 - 3*x + 1", "2*x**3 - 5*x**2 + 7", "x**4 + x + 1", "x**4 - 4*x**3 + x - 7", "x**4 + 2*x**2 + 5"] {
        let found = r.value_of(&format!("roots = solve({f}, x)")).unwrap();
        let degree = if f.starts_with("x**4") { 4 } else { 3 };
        assert_eq!(found.items().unwrap().len(), degree, "{f}: {found}");
        let values = r.value_of(&format!("map(roots, |x| {f})")).unwrap();
        for value in values.items().unwrap().iter() {
            assert!(real(value).abs() < 1e-9, "{f}: {value}");
        }
    }
    let mut number = |s: &str| real(&r.value_of(s).unwrap()).re;
    assert!((number("find_root(|x| cos(x) == x, 1)") - 0.7390851332151607).abs() < 1e-14);
    assert!((number("find_root(|x| cos(x) - x, 0..1)") - 0.7390851332151607).abs() < 1e-14);
    assert!((number("find_root(|x, y| [x**2 + y**2 == 4, x == y], 1, 2).y") - 2f64.sqrt()).abs() < 1e-12);
    assert!((number("n_integrate(|x| sin(x)/x, 0..1)") - 0.946083070367183).abs() < 1e-12);
    assert!((number("n_integrate(|x, y| x*y, 0..1, 0..2)") - 1.0).abs() < 1e-12);
    assert!((number("n_sum(|k| 1/k**2, 1..=inf)") - std::f64::consts::PI.powi(2) / 6.0).abs() < 1e-10);
    assert!((number("n_sum(|k| (-1)**k/(k + 1), 0..=inf)") - 2f64.ln()).abs() < 1e-12);
}

/// A function that decides by its argument has no formula, and numeric methods call it instead.
#[test]
fn a_program_is_a_function_too() {
    let mut r = Runtime::new();
    r.run("fn ramp(x) { if x < 1 { x } else { 2 - x } }").unwrap();
    r.run("fn heron(a) {\n    let x = a\n    for k in 0..30 { x = (x + a/x)/2 }\n    x\n}").unwrap();
    r.run("fn collatz(k) {\n    let steps = 0\n    while k > 1 {\n        k = if k % 2 == 0 { k/2 } else { 3*k + 1 }\n        steps += 1\n    }\n    steps\n}").unwrap();
    let mut number = |s: &str| to_real(&r.value_of(s).unwrap_or_else(|e| panic!("{s}: {e}"))).unwrap();
    assert!((number("n_integrate(ramp, 0..2)") - 1.0).abs() < 1e-9);
    assert!((number("n_integrate(|x| ramp(x)*2, 0..2)") - 2.0).abs() < 1e-9);
    assert!((number("find_root(|x| ramp(x) - 0.25, 1..2)") - 1.75).abs() < 1e-12);
    assert!((number("find_root(|x| heron(x) - 3, 5)") - 9.0).abs() < 1e-9);
    assert!((number("find_maximum(ramp, 0.5).value") - 1.0).abs() < 1e-6);
    assert_eq!(number("collatz(27)"), 111.0);
    assert_eq!(number("sum(collatz, 1..=5)"), 15.0);
    // A symbol cannot decide: the reason, not a guess.
    let error = r.run("ramp(z)").unwrap_err();
    assert!(error.to_string().contains("z < 1"), "{error}");
}

#[test]
fn differential_equations() {
    let mut r = Runtime::new();
    let mut number = |s: &str| to_real(&r.value_of(s).unwrap()).unwrap();
    assert!((number("y = ndsolve(|t, y| -y, 1, 0..5)\ny(3)") - (-3f64).exp()).abs() < 1e-8);
    assert!((number("s = ndsolve(|t, y, v| [v, -y], [0, 1], 0..10)\ns[0](10)") - 10f64.sin()).abs() < 1e-7);
    // Lorenz: chaotic, so only a short time has digits to compare, here with many small steps of the classical method.
    let slope = |[x, y, z]: [f64; 3]| [10.0 * (y - x), x * (28.0 - z) - y, x * y - 8.0 / 3.0 * z];
    let ahead = |s: [f64; 3], d: [f64; 3], h: f64| [s[0] + h * d[0], s[1] + h * d[1], s[2] + h * d[2]];
    let (mut s, h) = ([1.0; 3], 1e-4);
    for _ in 0..10_000 {
        let a = slope(s);
        let b = slope(ahead(s, a, h / 2.0));
        let c = slope(ahead(s, b, h / 2.0));
        let d = slope(ahead(s, c, h));
        s = ahead(ahead(ahead(ahead(s, a, h / 6.0), b, h / 3.0), c, h / 3.0), d, h / 6.0);
    }
    let lorenz = "s = ndsolve(|t, x, y, z| [10*(y - x), x*(28 - z) - y, x*y - 8/3*z], [1, 1, 1], 0..20)";
    let (x, z) = (number(&format!("{lorenz}\ns[0](1)")), number("s[2](20)"));
    assert!((x - s[0]).abs() < 1e-6, "{x} {s:?}");
    assert!((0.0..60.0).contains(&z), "{z}");
}

#[test]
fn the_founding_quotient() {
    let mut env = Runtime::new();
    let r = env.run("cancel((x**2 - a**2)/(x - a))").unwrap();
    assert_eq!((r.expr.to_string(), r.conditions.0.len()), ("a + x".into(), 1));
    assert_eq!(r.conditions.0[0].to_string(), "x ≠ a");
    let r = env.run("check_claim((x**2 - a**2)/(x - a) == x + a, x != a)").unwrap();
    assert_eq!(r.evidence, Evidence::Proved, "{r:?}");
    let r = env.run("verify_equal((x**2 - a**2)/(x - a), x + a)").unwrap();
    assert_eq!(r.evidence, Evidence::Proved, "{r:?}");
    assert_eq!(r.conditions.0[0].to_string(), "x ≠ a");
    let r = env.run("check_claim((x**2 - a**2)/(x - a) == x + a)").unwrap();
    assert_eq!(r.evidence, Evidence::Refuted, "{r:?}");
    assert!(r.expr.to_string().contains("counterexample: {x: a}"), "{}", r.expr);
    for (claim, evidence) in [
        ("check_claim((x + 1)**2 == x**2 + 2*x + 1)", Evidence::Proved),
        ("check_claim(sin(2*x) == 2*sin(x)*cos(x))", Evidence::Proved),
        ("check_claim((x + y)**2 == x**2 + y**2)", Evidence::Refuted),
        ("check_claim(x**2 >= 0)", Evidence::Proved),
        ("check_claim(x**2 > x)", Evidence::Refuted),
        ("check_claim(sqrt(x**2) == x)", Evidence::Refuted),
        ("check_claim(sqrt(x**2) == x, x > 0)", Evidence::Proved),
    ] {
        assert_eq!(env.run(claim).unwrap().evidence, evidence, "{claim}");
    }
}

/// The text of a value is a text that has this value.
#[test]
fn printed_values_read_back() {
    let mut r = Runtime::new();
    for source in [
        "x**2/3 - 2*sin(x)/(y + 1)", "[1, a, [2.5, \"t\"]]", "{a: 1, b: [x, y]}", "sum(|k| f0/k**x, 1..=m)", "integrate(|x| sin(sin(x)), 0..a)", "x < y && y <= 3", "qty(5, \"km/h\")", "interval(1, 2)",
        "piecewise([[x, x < 0], [1, x > 2]], y)", "bessel_j(2, x) + zeta(s)", "exp(-x**2)*2**(1/3)", "1.5 + 2.25*i", "rule(a, b)", "|x, y| x*y + 1", "sqrt(x)*golden_ratio", "derivative(f0, 2)(x)", "a..b",
    ] {
        let value = r.value_of(source).unwrap_or_else(|e| panic!("{source}: {e}"));
        let again = r.value_of(&value.to_string()).unwrap_or_else(|e| panic!("{source} -> {value}: {e}"));
        assert_eq!(value, again, "{source}: {value}");
    }
}

#[test]
fn broken_input_is_an_error_and_never_a_panic() {
    let mut r = Runtime::new();
    r.env_mut().fuel_limit = 200_000;
    let deep = "(".repeat(5000);
    let tower = "sin(".repeat(90) + "x" + &")".repeat(90);
    let chain = "1+".repeat(3000) + "1";
    let sources = [
        "", " ", "(", ")", "1 +", "* 2", "f(", "[1, 2", "[[", "fn f(", "|x|", "|", "\"open", "/* open", "1..", "..", "a -> -> b", "#", "&", "x.", "x.eval(", "1 / 0", "0**-1",
        "0/0", "f = ", "= 3", "5 = 3", "pi = 3", "x = x + 1\nx", "fn f(x) { f(x + 1) }\nf(1)", "while true { 1 }", "table(|i| 1, 1..=10**12)", "2**(10**9)", "10**10**10", "range(1, 10, 0)",
        "[1, 2] + [1, 2, 3]", "[1, 2][5]", "sin()", "sin(1, 2, 3)", "diff()", "diff(x)", "limit(x)", "series(x, x)", "sum(k, k)", "apart(1/0)", "factor(1/(x - x))", "€", "qty(3, \"zorkmid\")", "u.zorkmid",
        "\u{0}", "é̂", "inf - inf", "ln(0)", "1e999999999", "factorial(9999999999999999999)", "a b c d e f ( g", "1 2 3", "''", "{1}", "{a: 1", "fn f(x, x) { x }\nf(1, 2)", "nil + 1", "true*x",
        "plot(sin)", "plot(|x| x)", "plot(|x| x, 1..0)", "solve(1)", "ndsolve(1, 2, 3)", "map(1, 2)", "fold()", "table()", "nest(|x| x, 1, 10**12)", "x()", "pi(3)", "[1,2](3)",
        &deep, &tower, &chain,
    ];
    for s in sources {
        let _ = r.run(s).map(|r| (r.expr.to_string(), format!("{:?}", r.expr), to_latex(&r.expr)));
    }
    assert!(matches!(r.run("while true { 1 }"), Err(MathsError::OutOfFuel)));
    let error = r.run("Sine(1)").unwrap_err().to_string();
    assert!(error.contains("there is no function `Sine`"), "{error}");
    let error = r.run("sin = 3").unwrap_err().to_string();
    assert!(error.contains("`sin` is built in"), "{error}");
    assert_eq!(r.run("1 + 1").unwrap().expr.to_string(), "2");
    // Every prefix of a long input, as a reader types it.
    let typed = "f = |x| [sin(x)**2, (3*u.m/u.s).to(\"km/h\"), a.eval({b: c}), (|p, r| p + 2)(1, 2), \"t\", {k: 1}, 0..5, sqrt(2**2)*interval(1, 2)]";
    for (end, _) in typed.char_indices() {
        let _ = r.run(&typed[..end]);
    }
}

#[test]
fn another_thread_ends_a_run() {
    let mut r = Runtime::new();
    let stop = r.stop_handle();
    let waker = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(30));
        stop.stop();
    });
    assert_eq!(r.run("while true { 1 }").unwrap_err(), MathsError::Cancelled);
    waker.join().unwrap();
    r.stop_handle().clear();
    assert_eq!(r.run("1 + 1").unwrap().expr.to_string(), "2");
}

#[test]
fn every_unit_and_law_has_its_name() {
    let mut env = Runtime::new();
    for name in "m km cm mm s ms min h kg g N J W Pa Hz V A ohm K mol rad deg c G h_planck hbar k_B eV au ly".split(' ') {
        let e = env.value_of(&format!("3*u.{name}")).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(matches!(e, Expr::Quantity(_)), "{name}: {e}");
    }
}
