//! The zeros of zeta, the functions around them and the primes they count, and the pictures of all these.

use makepad_maths_core::graphics::{Color, Graphic, Graphic2D, Graphic3D, Mesh3D, Node2, Node3, RgbaRaster};
use makepad_maths_core::{Expr, Runtime};

/// The value of `n(source)`, as a complex number.
fn complex(env: &mut Runtime, source: &str) -> (f64, f64) {
    match env.value_of(&format!("n({source})")) {
        Ok(Expr::Complex(re, im)) => (re, im),
        Ok(e) => (e.to_f64().unwrap_or(f64::NAN), 0.0),
        Err(_) => (f64::NAN, f64::NAN),
    }
}

fn real(env: &mut Runtime, source: &str) -> f64 {
    let (x, y) = complex(env, source);
    assert!(y == 0.0, "{source} is not real: {x} + {y} I");
    x
}

/// Compares numbers by their distance, relative to the larger of 1 and their size; every miss is reported.
fn near(cases: &[(&str, f64, f64)], tolerance: f64) {
    let mut env = Runtime::new();
    let mut wrong = String::new();
    for &(source, re, im) in cases {
        let (x, y) = complex(&mut env, source);
        let off = (x - re).hypot(y - im) / re.hypot(im).max(1.0);
        if !(off <= tolerance) {
            wrong += &format!("\n{source}: got {x} + {y} I, wanted {re} + {im} I, off by {off:.1e}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

fn check(cases: &[(&str, &str)]) {
    let mut env = Runtime::new();
    for (input, expected) in cases {
        let r = env.run(input).unwrap_or_else(|e| panic!("{input}: {e}"));
        assert_eq!((r.expr.to_string().as_str(), r.diagnostics.len()), (*expected, 0), "{input}: {:?}", r.diagnostics);
    }
}

fn picture(source: &str) -> Graphic {
    let mut env = Runtime::new();
    let r = env.run(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    let Expr::Graphic(g) = r.expr else { panic!("{source}: {:?}", r.diagnostics) };
    // Each picture is the expression that writes it.
    let written = env.env_mut().evaluate(&g.to_expr()).unwrap();
    assert_eq!(written, Expr::Graphic(g.clone()), "{source}");
    assert_eq!(Graphic::from_expr(&g.to_expr()).unwrap(), *g, "{source}");
    (*g).clone()
}

fn flat(source: &str) -> Graphic2D {
    let Graphic::D2(g) = picture(source) else { panic!("{source} is not flat") };
    g
}

fn solid(source: &str) -> Graphic3D {
    let Graphic::D3(g) = picture(source) else { panic!("{source} is not in space") };
    g
}

fn image(g: &Graphic2D) -> RgbaRaster {
    let mut out = None;
    g.walk(&mut |n, _| if let Node2::RgbaRaster(r) = n { out = Some(r.clone()) });
    out.unwrap()
}

fn mesh(g: &Graphic3D) -> Mesh3D {
    let mut out = None;
    g.walk(&mut |n, _| if let Node3::Mesh(m) = n { out = Some((**m).clone()) });
    out.unwrap()
}

// The values with many digits come from a separate Euler-Maclaurin sum with 60 digits.

#[test]
fn zeros_lie_where_zeta_vanishes() {
    let mut env = Runtime::new();
    for (k, height) in [
        (1, 14.134725141734693790), (2, 21.022039638771554993), (3, 25.010857580145688763), (10, 49.773832477672302182), (50, 143.11184580762063274),
        (100, 236.52422966581620580), (200, 396.38185422259218693),
    ] {
        let (re, im) = complex(&mut env, &format!("zeta_zero({k})"));
        assert!(re == 0.5 && (im - height).abs() < 1e-13, "zero {k}: {im:?}");
        assert_eq!(complex(&mut env, &format!("zeta_zero(-{k})")), (0.5, -im));
    }
    let mut below = 0.0;
    for k in 1..=200 {
        let (_, height) = complex(&mut env, &format!("zeta_zero({k})"));
        assert!(height > below, "zero {k} at {height} after {below}");
        below = height;
        if k <= 50 {
            let (x, y) = complex(&mut env, &format!("zeta(zeta_zero({k}))"));
            assert!(x.hypot(y) < 1e-11, "Zeta at zero {k}: {x} + {y} I");
        }
    }
    // As many as Riemann and von Mangoldt count: S(T) stays below 1 here.
    let counted = real(&mut env, &format!("riemann_siegel_theta({below} + 0.5)/pi + 1"));
    assert!((counted - 200.0).abs() < 1.0, "{counted}");
    assert!(env.value_of("zeta_zero(0)").is_err() && env.value_of("zeta_zero(1.5)").is_err());
}

#[test]
fn the_critical_line_is_real() {
    near(&[
        ("riemann_siegel_theta(0.5)", -1.125052715405563, 0.0), ("riemann_siegel_z(0.5)", -1.0653492124937793, 0.0),
        ("riemann_siegel_theta(5)", -3.4596203753634627, 0.0), ("riemann_siegel_z(5)", -0.7388634282752647, 0.0),
        ("riemann_siegel_theta(17.5)", -0.17867500146499452, 0.0), ("riemann_siegel_z(17.5)", 2.301845755335057, 0.0),
        // Both sides of the change from Gamma to Stirling's series.
        ("riemann_siegel_theta(29.75)", 7.862913220121007, 0.0), ("riemann_siegel_z(29.75)", 0.9683655460343181, 0.0),
        ("riemann_siegel_theta(30.25)", 8.253728828225166, 0.0), ("riemann_siegel_z(30.25)", 0.2363084780547738, 0.0),
        ("riemann_siegel_theta(-100)", -87.97216523178722, 0.0), ("riemann_siegel_z(-100)", 2.6926970566644637, 0.0),
        ("riemann_siegel_theta(396.25)", 622.5456897657688, 0.0), ("riemann_siegel_z(396.25)", 0.2819411862252888, 0.0),
        ("riemann_siegel_theta(1000.5)", 2035.8139600703494, 0.0), ("riemann_siegel_z(1000.5)", 2.5492611355555557, 0.0),
    ], 1e-13);
    let mut env = Runtime::new();
    for t in ["0.3", "9.7", "28.1", "33.3", "77.7"] {
        let (x, y) = complex(&mut env, &format!("exp(i*riemann_siegel_theta({t}))*zeta(1/2 + i*{t})"));
        let z = real(&mut env, &format!("riemann_siegel_z({t})"));
        assert!((x - z).abs() < 1e-13 && y.abs() < 1e-13, "{t}: {x} + {y} I, {z}");
        // The complex form goes on from the real one.
        let (x, y) = complex(&mut env, &format!("riemann_siegel_z({t} + 0.000000000001*i)"));
        assert!((x - z).abs() < 1e-10 && y.abs() < 1e-10, "{t}: {x} + {y} I, {z}");
    }
    let mut before = real(&mut env, "riemann_siegel_z(10)");
    for k in 1..=10 {
        let height = complex(&mut env, &format!("zeta_zero({k})")).1;
        let (below, above) = (real(&mut env, &format!("riemann_siegel_z({height} - 0.000001)")), real(&mut env, &format!("riemann_siegel_z({height} + 0.000001)")));
        assert!(below * above < 0.0 && below * before > 0.0, "no change of sign at zero {k}: {below} {above}");
        before = above;
    }
}

#[test]
fn xi_is_symmetric_and_whole() {
    let mut env = Runtime::new();
    check(&[("[riemann_xi(0), riemann_xi(1)]", "[1/2, 1/2]")]);
    for s in ["0.3 + 4*i", "0.9 - 17*i", "-2.5 + 8*i", "0.1 + 0.2*i", "1.000001", "0.62 + 60*i", "-4", "3.7"] {
        let (a, b) = (complex(&mut env, &format!("riemann_xi({s})")), complex(&mut env, &format!("riemann_xi(1 - ({s}))")));
        let size = a.0.hypot(a.1);
        assert!(size > 0.0 && (a.0 - b.0).hypot(a.1 - b.1) < 1e-11 * size, "{s}: {a:?} {b:?}");
        // Against its definition, except where a factor has no value or few digits.
        let c = complex(&mut env, &format!("({s})*(({s}) - 1)/2*pi**(-({s})/2)*gamma(({s})/2)*zeta({s})"));
        assert!(s == "-4" || s == "1.000001" || (a.0 - c.0).hypot(a.1 - c.1) < 1e-11 * size, "{s}: {a:?} {c:?}");
    }
    assert!((real(&mut env, "riemann_xi(1.0)") - 0.5).abs() < 1e-15 && (real(&mut env, "riemann_xi(0.0)") - 0.5).abs() < 1e-15);
    // Real on the critical line, and with a logarithm where it has no double.
    real(&mut env, "riemann_xi(0.5 + 20.0*i)");
    let (size, _) = complex(&mut env, "log_riemann_xi(0.5 + 3000*i)");
    assert!(size.is_finite() && size < -2000.0, "{size}");
}

#[test]
fn slopes_of_zeta() {
    let cases = [
        ("0.5 + 14.125*i", 0.7810396443637291, 0.1306598389115436, -0.40493009392153023, 102.74353377255638),
        ("0.5", -3.9226461392091516, 0.0, 2.6860917096128327, 0.0),
        ("2.0", -0.9375482543158438, 0.0, -0.5699609930945329, 0.0),
        ("0.25 + 30*i", 2.233932089252221, 0.05080608005811728, -1.8693749443141365, 1.8613704413451901),
        ("0.75 - 7.5*i", -0.03811464999894063, 0.19508489648773486, -0.0796055501801904, 0.1499945701045444),
        ("1.0009765625 + 0.0009765625*i", 0.07280638223764942, 524287.9999905348, -511.422967485689, 511.99981694794275),
        ("3 + 40.0*i", 0.032137364101654166, 0.04842161220557242, 0.03076630156805624, 0.05402391258180527),
        ("100.0*i", -13.734190492904133, -0.7056474120176653, -2.1087527205963723, -0.04961554572047304),
        ("0.5 + 300*i", 2.6788258013548027, -4.003896002795689, -1.9329524726414962, -5.924843368221435),
        ("-1.0", -0.16542114370045094, 0.0, 1.9850537244054112, 0.0),
        ("-3.5 + 2.25*i", 0.053436816200910994, 0.026211563425223596, 0.30758050067746323, -1.025536217957469),
        ("-2.5 + 60*i", -1225.0618655959997, -1400.0181765002205, -2.330311778966143, -0.08240248326964605),
        ("-30.0 + 4*i", -26897579917.194687, 32671284149.6122, -1.588418873564978, -1.440415325050331),
        ("12.5 + 8*i", -8.757236893836026e-05, -7.984047111892727e-05, -8.757048289739802e-05, -7.98202288153893e-05),
    ];
    let named: Vec<(String, f64, f64)> = cases.iter().flat_map(|c| [(format!("zeta_prime({})", c.0), c.1, c.2), (format!("log_zeta_deriv({})", c.0), c.3, c.4)]).collect();
    near(&named.iter().map(|c| (c.0.as_str(), c.1, c.2)).collect::<Vec<_>>(), 1e-12);
    // At the zeros on the real axis the slope is all there is.
    near(&[("zeta_prime(-2.0)", -0.03044845705839327, 0.0), ("zeta_prime(-8.0)", 0.008316161985602248, 0.0), ("zeta_prime(0)", -0.9189385332046727, 0.0)], 1e-14);
    // The five-point difference quotient of Zeta itself.
    let mut env = Runtime::new();
    for s in ["0.5 + 21*i", "0.1 + 5*i", "0.95 - 33*i", "-1.5 + 12*i", "1.7"] {
        let mut at = |h: f64| complex(&mut env, &format!("zeta({s} + {h:.4})"));
        let h = 1e-3;
        let (a, b, c, d) = (at(-2.0 * h), at(-h), at(h), at(2.0 * h));
        let quotient = |a: f64, b: f64, c: f64, d: f64| (a - 8.0 * b + 8.0 * c - d) / (12.0 * h);
        let (x, y) = (quotient(a.0, b.0, c.0, d.0), quotient(a.1, b.1, c.1, d.1));
        let (p, q) = complex(&mut env, &format!("zeta_prime({s})"));
        assert!((x - p).hypot(y - q) < 1e-9 * p.hypot(q).max(1.0), "{s}: {p} + {q} I, {x} + {y} I");
    }
}

#[test]
fn a_contour_counts_the_zeros_inside() {
    let mut env = Runtime::new();
    for (top, count) in [(10, 0.0), (18, 1.0), (23, 2.0), (28, 3.0)] {
        // Around -1..2 and 1..top, counterclockwise; the pole lies below.
        let (re, im) = complex(&mut env, &format!(
            "(n_integrate(|x| log_zeta_deriv(x + i), -1..2) + i*n_integrate(|y| log_zeta_deriv(2 + i*y), 1..{top})
            - n_integrate(|x| log_zeta_deriv(x + {top}*i), -1..2) - i*n_integrate(|y| log_zeta_deriv(-1 + i*y), 1..{top}))/(2*pi*i)"
        ));
        assert!((re - count).hypot(im) < 1e-4, "up to {top}: {re} + {im} I");
    }
    near(&[("n_integrate(|x| e**(i*x), 0..pi)", 0.0, 2.0)], 1e-12);
}

#[test]
fn zeros_build_the_staircase_of_primes() {
    let mut env = Runtime::new();
    check(&[("[chebyshev_psi(1), chebyshev_psi(1.99), chebyshev_psi(-3)]", "[0, 0, 0]")]);
    let direct = |x: u64| -> f64 {
        let is_prime = |n: u64| n > 1 && (2..).take_while(|d| d * d <= n).all(|d| n % d != 0);
        (2..=x).filter(|n| is_prime(*n)).map(|p| (x as f64).log(p as f64 * (1.0 - 1e-15)).floor() * (p as f64).ln()).sum()
    };
    for x in [2, 10, 100, 1024, 5000] {
        let got = real(&mut env, &format!("chebyshev_psi({x})"));
        assert!((got - direct(x)).abs() < 1e-9, "{x}: {got}, not {}", direct(x));
    }
    // It steps at prime powers and nowhere else.
    for (n, step) in [(6, 0.0), (7, 7f64.ln()), (8, 2f64.ln()), (9, 3f64.ln()), (10, 0.0)] {
        let up = real(&mut env, &format!("chebyshev_psi({n}) - chebyshev_psi({n} - 0.01)"));
        assert!((up - step).abs() < 1e-12, "{n}: {up}");
    }
    // On both sides of the end of the table.
    let (below, above) = (real(&mut env, "chebyshev_psi(1048000)"), real(&mut env, "chebyshev_psi(1100000)"));
    assert!((below / 1048000.0 - 1.0).abs() < 2e-3 && (above / 1100000.0 - 1.0).abs() < 2e-3, "{below} {above}");

    for x in [10.5, 15.0, 21.0, 50.5, 93.0] {
        let (sum, steps) = (real(&mut env, &format!("explicit_psi({x}, 30)")), real(&mut env, &format!("chebyshev_psi({x})")));
        assert!((sum - steps).abs() < 1.6, "{x}: {sum}, not {steps}");
    }
    // Between two steps more zeros come closer.
    let mut off = |n: u32| real(&mut env, &format!("mean(table(|x| abs(explicit_psi(x, {n}) - chebyshev_psi(x)), (20.25..=60.25).step(0.5)))"));
    let (few, more) = (off(10), off(200));
    assert!(more < 0.6 * few && more < 0.35, "{few} {more}");
    // The sum itself, against the zeros one by one.
    let sum = "(x - 2*re(sum(|k| x**zeta_zero(k)/zeta_zero(k), 1..=30)) - ln(2*pi) - ln(1 - x**(-2))/2).eval({x: 42.5})";
    assert!((real(&mut env, sum) - real(&mut env, "explicit_psi(42.5, 30)")).abs() < 1e-11);
    // A zero off the line outgrows the others.
    let mut swell = |sigma: f64, x: f64| {
        let all: Vec<f64> = (0..40).map(|i| x * (1.0 + f64::from(i) / 100.0)).map(|x| real(&mut env, &format!("explicit_psi({x}, 30, {sigma}, 20) - explicit_psi({x}, 30)"))).collect();
        all.iter().fold(0f64, |m, d| m.max(d.abs())) / x.sqrt()
    };
    let (on, off) = ((swell(0.5, 100.0), swell(0.5, 10000.0)), (swell(0.72, 100.0), swell(0.72, 10000.0)));
    assert!((on.1 / on.0 - 1.0).abs() < 0.1, "the wave of a zero on the line grows like the others: {on:?}");
    assert!((off.1 / off.0 - 100f64.powf(0.22)).abs() < 0.3 && off.1 > 3.0 * on.1, "{off:?}");
}

#[test]
fn functions_of_several_arguments_reach_plots_and_derivatives() {
    check(&[
        ("diff(zeta(s), s)", "zeta_prime(s)"),
        ("diff(zeta(s**2), s)", "2*s*zeta_prime(s**2)"),
        ("diff(bessel_j(n, x), x)", "bessel_j(n - 1, x)/2 - bessel_j(n + 1, x)/2"),
        ("diff(bessel_j(0, x), x)", "-bessel_j(1, x)"),
        ("diff(poly_log(s, z), z)", "poly_log(s - 1, z)/z"),
        ("diff(hurwitz_zeta(s, a), a)", "-s*hurwitz_zeta(s + 1, a)"),
        // No rule for an order: the derivative stays.
        ("diff(bessel_j(n, x), n)", "diff(bessel_j(n, x), n)"),
    ]);
    let mut env = Runtime::new();
    for (f, x) in [
        ("bessel_j(1.5, x)", 2.3), ("bessel_y(2, x)", 2.3), ("bessel_i(1, x)", 1.3), ("bessel_k(0, x)", 1.3), ("poly_log(2.5, x)", 0.4), ("hurwitz_zeta(3, x)", 1.4), ("lambert_w(-1, x)", -0.2),
        ("gamma(2.5, x)", 1.2), ("poly_gamma(2, x)", 1.7), ("beta(x, 2.5)", 1.2), ("beta(2.5, x)", 1.2), ("beta(x, x)", 1.2), ("chebyshev_t(2.5, x)", 0.3), ("hermite_h(n, x)", 0.3),
        ("laguerre_l(n, x)", 0.7), ("laguerre_l(n, 0.5, x)", 0.7), ("legendre_p(n, x)", 0.3), ("riemann_siegel_theta(x)", 20.0), ("riemann_siegel_z(x)", 20.0),
        ("riemann_xi(x)", 0.3), ("log_riemann_xi(x)", 3.0),
    ] {
        let (slope, im) = complex(&mut env, &format!("(diff({f}, x)).eval({{x: {x}, n: 4}})"));
        let mut at = |h: f64| complex(&mut env, &format!("({f}).eval({{x: {}, n: 4}})", x + h)).0;
        let h = 1e-3;
        let expected = (8.0 * (at(h) - at(-h)) - (at(2.0 * h) - at(-2.0 * h))) / (12.0 * h);
        assert!((slope - expected).abs() < 1e-8 * expected.abs().max(1.0) && im.abs() < 1e-10, "{f}: {slope} + {im} I, not {expected}");
    }
    // Every number of arguments reaches the compiled numbers.
    near(&[
        ("n_integrate(|x| gamma(2.5, x), 0..1) - gamma(2.5, 1) - gamma(3.5) + gamma(3.5, 1)", 0.0, 0.0),
        ("n_integrate(|x| poly_gamma(1, x), 1..2)", 1.0, 0.0),
    ], 1e-9);
    for source in ["plot(|x| gamma(2, 1.5)*x, 0..1)", "plot(|x| gamma(2.5, x), 0..4)", "plot(|x| poly_gamma(1, x), 0.5..3)", "plot(|x| lambert_w(-1, x), -0.3..-0.05)",
        "plot(|x| [chebyshev_psi(x), explicit_psi(x, 10), explicit_psi(x, 10, 0.7, 20)], 2..30)", "plot(|t| 9.81*u.m/u.s**2*t, 0..5)", "plot(|t| riemann_siegel_z(t), 0..40)",
        "complex_plot(|z| lambert_w(1, z), 2, {plot_points: 12})"] {
        let g = flat(source);
        assert!(source.starts_with("complex") || g.curves().iter().all(|c| c.segs.iter().any(|s| s.points.len() > 10)) && !g.curves().is_empty(), "{source}");
    }
}

#[test]
fn a_quotient_of_units_leaves_the_variable_beside_it() {
    check(&[
        ("(9.81*u.m/u.s**2*t).eval({t: 2})", "qty(19.62, \"m/s^2\")"),
        ("9.81*u.m/u.s**2*t == t*9.81*u.m/u.s**2", "true"),
        ("1/2*g*t**2", "g*t**2/2"),
        ("1/2*m*v**2", "m*v**2/2"),
        ("diff(3*s, s)", "3"),
        // Letters without `u.` are variables.
        ("diff(2*m/s*x, s)", "-2*m*x/s**2"),
    ]);
}

#[test]
fn complex_plots_ring_and_spin() {
    let g = flat("complex_plot(|s| zeta(s), (-3 + 0*i)..(4 + 30*i), {plot_points: [70, 300]})");
    let r = image(&g);
    let at = |x: f64, y: f64| {
        let (i, j) = (((x + 3.0) * 10.0) as usize, (y * 10.0) as usize);
        let p = &r.pixels[4 * (j * 70 + i)..][..4];
        [0, 1, 2].map(|k| f64::from(p[k]))
    };
    let light = |c: [f64; 3]| c.iter().sum::<f64>();
    for height in [14.134725, 21.022040, 25.010858] {
        assert!(light(at(0.5, height)) < 0.6 * light(at(1.4, height)), "the zero at {height} is no dark eye: {:?}", at(0.5, height));
    }
    assert!(light(at(1.0, 0.05)) > 600.0, "the pole glows: {:?}", at(1.0, 0.05));
    // Rings where the size is a power of 2.
    let mut rings = 0;
    let mut env = Runtime::new();
    g.walk(&mut |n, _| if let Node2::Line(l) = n {
        rings += 1;
        let p = l[l.len() / 2];
        let size = complex(&mut env, &format!("abs(zeta({} + {}*i))", p[0], p[1])).0.log2();
        assert!((size - size.round()).abs() < 0.12, "{p:?} is between two rings: {size}");
    });
    assert!(rings > 5, "{rings}");
    let mut bare = 0;
    flat("complex_plot(|z| z, 2, {plot_points: 20, mesh: nil})").walk(&mut |n, _| bare += usize::from(matches!(n, Node2::Line(_))));
    assert_eq!(bare, 0);
    // All hues are strong, and none much brighter than its neighbours.
    let hues: Vec<[f64; 3]> = (0..=360).map(|k| Color::of_phase(f64::from(k) / 360.0)).map(|c| [c.r, c.g, c.b]).collect();
    let luminance = |c: &[f64; 3]| 0.2126 * c[0].powf(2.2) + 0.7152 * c[1].powf(2.2) + 0.0722 * c[2].powf(2.2);
    let (lo, hi) = hues.iter().map(luminance).fold((1f64, 0f64), |(a, b), l| (a.min(l), b.max(l)));
    assert!(lo > 0.2 && hi < 0.65, "{lo} {hi}");
    for (a, b) in hues.iter().zip(&hues[1..]) {
        assert!((0..3).all(|k| (a[k] - b[k]).abs() < 0.05), "{a:?} {b:?}");
        assert!(a.iter().fold(0f64, |m, x| m.max(*x)) - a.iter().fold(1f64, |m, x| m.min(*x)) > 0.4, "{a:?} is gray");
    }
}

#[test]
fn the_relief_of_zeta_takes_planes_and_markers() {
    let plain = solid("complex_plot_3d(|s| zeta(s), (-1 + 0*i)..(3 + 30*i), {plot_points: [40, 120]})");
    let m = mesh(&plain);
    assert_eq!(m.colors.len(), m.positions.len());
    assert!(m.lines.len() > 5 && m.lines.iter().all(|l| l.len() > 1));
    let [low, top] = plain.frame.axes[2].range.unwrap();
    assert!(low == 0.0 && (1.0..5.0).contains(&top), "{low} {top}");
    // The height is ln(1 + |f|), and the pole an open rim at the top.
    let mut env = Runtime::new();
    // The points of the grid; those of the lines lie on the triangles between them.
    let on_grid = |x: f64, step: f64| (x / step - (x / step).round()).abs() < 1e-9;
    let corners: Vec<_> = m.positions.iter().filter(|p| p[2] < top && on_grid(p[0], 0.1) && on_grid(p[1], 0.25)).collect();
    assert!(corners.len() > 4000, "{}", corners.len());
    for p in corners.iter().step_by(97) {
        let size = complex(&mut env, &format!("abs(zeta({} + {}*i))", p[0], p[1])).0;
        assert!((p[2] - size.ln_1p()).abs() < 1e-9, "{p:?}: {size}");
    }
    let rim: Vec<_> = m.positions.iter().filter(|p| p[2] == top).collect();
    assert!(!rim.is_empty() && rim.iter().any(|p| (p[0] - 1.0).hypot(p[1]) < 0.6), "{top}");
    // The axis is marked with |f|.
    let ticks = plain.frame.axes[2].ticks.clone().unwrap();
    assert!(ticks.iter().all(|(at, label)| (at.exp_m1() - label.to_f64().unwrap()).abs() < 1e-12) && ticks.len() > 2, "{ticks:?}");
    // The critical line, drawn on the surface.
    let marked = mesh(&solid("complex_plot_3d(|s| zeta(s), (-1 + 0*i)..(3 + 30*i), {plot_points: [41, 60], mesh: [[1/2], []]})"));
    assert!(marked.lines.iter().any(|l| l.len() > 50 && l.iter().all(|i| (marked.positions[*i as usize][0] - 0.5).abs() < 1e-9)));

    let g = solid("show(complex_plot_3d(|s| zeta(s), (0 + 10*i)..(1 + 30*i), {plot_points: 24}), graphics_3d([cyan, opacity(0.18), polygon([[0.5, 10, 0], [0.5, 30, 0], [0.5, 30, 1.5], [0.5, 10, 1.5]]), opacity(1), gold, table(|k| [sphere([0.5, im(zeta_zero(k)), 0], 0.1), line([[0.5, im(zeta_zero(k)), 0], [0.5, im(zeta_zero(k)), 1.5]])], 1..=3)]))");
    let (mut glass, mut spheres, mut opaque) = (0, 0, 0);
    g.walk(&mut |n, s| match n {
        Node3::Polygon(_) => glass += usize::from(s.opacity == 0.18),
        Node3::Sphere { .. } => spheres += 1,
        Node3::Mesh(m) => opaque += usize::from(s.opacity == 1.0 && !m.colors.is_empty()),
        _ => {}
    });
    assert_eq!((glass, spheres, opaque), (1, 3, 1));
    assert!(g.frame.axes[2].range.unwrap()[0] <= 0.0 && g.frame.axes[2].range.unwrap()[1] >= 1.5);
}

#[test]
fn streamlines_lie_over_the_colours() {
    let g = flat("show(complex_plot(|x| zeta(x), (0 + 10*i)..(1 + 30*i), {plot_points: [20, 80]}), stream_plot(|x, y| [re(log_zeta_deriv(x + i*y)), -im(log_zeta_deriv(x + i*y))], 0..1, 10..30, {stream_style: white}), graphics([gold, table(|k| disk([0.5, im(zeta_zero(k))], 0.05), 1..=3)]))");
    assert!(matches!(&g.nodes[0], Node2::Group(n) if n.iter().any(|n| matches!(n, Node2::RgbaRaster(_)))));
    assert_eq!((g.frame.x.range, g.frame.y.range), (Some([0.0, 1.0]), Some([10.0, 30.0])));
    let (mut arrows, mut white, mut disks) = (0, 0, 0);
    let mut opacities = Vec::new();
    g.walk(&mut |n, s| match n {
        Node2::Arrow(p) => {
            arrows += 1;
            white += usize::from(s.color == Color::named("White"));
            opacities.push(s.opacity);
            assert!(p.len() > 1 && p.iter().flatten().all(|x| x.is_finite()));
        }
        Node2::Disk(_) => disks += 1,
        _ => {}
    });
    assert!(arrows > 40 && white == arrows && disks == 3, "{arrows} {white} {disks}");
    let spread = opacities.iter().fold([1f64, 0.0], |[a, b], o| [a.min(*o), b.max(*o)]);
    assert!(spread[0] >= 0.25 && spread[0] < 0.6 && spread[1] > 0.8 && spread[1] <= 1.0, "{spread:?}");
    // Lines are closer to each other around a place of rest.
    let points = |source: &str| {
        let mut all = Vec::new();
        flat(source).walk(&mut |n, _| if let Node2::Arrow(p) | Node2::Line(p) = n { all.push(p.clone()) });
        all
    };
    let lines = points("stream_plot(|x, y| [x, -y], -1..1, -1..1, {stream_points: 16})");
    let through = |x: f64, y: f64, r: f64| lines.iter().filter(|l| l.iter().any(|p| (p[0] - x).abs().max((p[1] - y).abs()) < r)).count();
    assert!(through(0.0, 0.0, 0.2) > through(0.7, 0.7, 0.2), "{} {}", through(0.0, 0.0, 0.2), through(0.7, 0.7, 0.2));
}
