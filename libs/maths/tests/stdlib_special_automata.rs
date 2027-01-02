//! The special functions, whole numbers, counting, automata and hypergraphs of the standard library.

use makepad_maths_core::expr::numeric::{enclose, NumProg};
use makepad_maths_core::graphics::Graphic;
use makepad_maths_core::{syntax, Expr, MathsError, Runtime, SymId};

/// Runs each input in one session and compares the printed result; every mismatch is reported.
fn check(cases: &[(&str, &str)]) {
    let mut env = Runtime::new();
    let mut wrong = String::new();
    for (input, expected) in cases {
        let got = match env.run(input) {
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

/// The value of `n(source)`, as a complex number.
fn complex(env: &mut Runtime, source: &str) -> (f64, f64) {
    match env.value_of(&format!("n({source})")) {
        Ok(Expr::Complex(re, im)) => (re, im),
        Ok(e) => (e.to_f64().unwrap_or(f64::NAN), 0.0),
        Err(_) => (f64::NAN, f64::NAN),
    }
}

/// Compares numbers by their relative error; every miss is reported.
fn near(cases: &[(&str, f64, f64)], tolerance: f64) {
    let mut env = Runtime::new();
    let mut wrong = String::new();
    for &(source, re, im) in cases {
        let (x, y) = complex(&mut env, source);
        let off = (x - re).hypot(y - im) / re.hypot(im);
        if !(off <= tolerance) {
            wrong += &format!("\n{source}: got {x} + {y} I, wanted {re} + {im} I, off by {off:.1e}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// The whole numbers of a (nested) list, in order.
fn whole(e: &Expr) -> Vec<i64> {
    match e.items() {
        Some(items) => items.iter().flat_map(whole).collect(),
        None => vec![e.to_f64().unwrap_or_else(|| panic!("{e} is no number")) as i64],
    }
}

fn rows(env: &mut Runtime, source: &str) -> Vec<Vec<i64>> {
    let e = env.value_of(source).unwrap();
    e.items().unwrap().iter().map(whole).collect()
}

#[test]
fn values_agree_with_a_130_digit_reference() {
    near(&[
        ("gamma(0.25)", 3.625609908221908, 0.0), ("poly_gamma(0.25)", -4.2274535333762655, 0.0), ("gamma(-2.75)", -1.0044979832303123, 0.0),
        ("poly_gamma(-2.75)", -1.959055264977997, 0.0), ("gamma(2.5 - 1.25*i)", 0.5387173208874148, -0.7516029084919345),
        ("poly_gamma(2.5 - 1.25*i)", 0.8614311824530847, -0.55205319884825), ("gamma(-3.5 + 2.25*i)", -0.0008350858605478366, -7.60536413225647e-05),
        ("poly_gamma(-3.5 + 2.25*i)", 1.524781553746031, 2.630874695305878), ("log_gamma(-3.5 + 2.25*i)", -7.083845984448395, -9.33395566865668),
        ("log_gamma(0.5 + 40*i)", -61.912914538591195, 107.55621986920906), ("poly_gamma(2, 2.5 - 1.25*i)", -0.08298996298543355, -0.15518124501710326),
        ("gamma(2.5, 2)", 0.7303608140431147, 0.0), ("gamma(2.5 - 1.25*i, 0.5 + 3*i)", -13.142730538354744, -5.1942251094791025), ("zeta(0.5)", -1.4603545088095868, 0.0),
        ("zeta(1.5)", 2.612375348685488, 0.0), ("zeta(3)", 1.2020569031595942, 0.0), ("zeta(-3.5)", 0.004441011335479432, 0.0),
        ("zeta(0.5 + 10*i)", 1.5448952202967527, -0.11533646527127338), ("zeta(-2.5 + 30*i)", -104.12779822104207, 16.692591553446935),
        ("zeta(3 - 4*i)", 0.8905549069650732, 0.00807594542432726), ("hurwitz_zeta(-0.5, 0.3125)", 0.09327013498683615, 0.0),
        ("hurwitz_zeta(-9.25, 1.875)", -0.2940063564222975, 0.0), ("hurwitz_zeta(-20.5, 6.4375)", -1208941326862912.8, 0.0),
        ("hurwitz_zeta(2.5, 0.75)", 2.491542385511935, 0.0), ("hurwitz_zeta(0.5 + 10*i, 0.25)", 0.043386611063231384, 0.7680804222832587),
        ("poly_log(3, 0.5)", 0.5372131936080402, 0.0), ("poly_log(1.5, -0.875)", -0.6877145969000255, 0.0),
        ("poly_log(-0.5, 0.25 + 0.75*i)", -0.50771272223138, 0.5049630491145574), ("erf(0.5)", 0.5204998778130465, 0.0), ("erf(1)", 0.8427007929497149, 0.0),
        ("erf(2.5 - 1.25*i)", 0.9983452221740688, -0.0006757278098157495), ("erf(-0.25 + 5*i)", -4977668393.346356, -5984919008.138982),
        ("erfc(5)", 1.537459794428035e-12, 0.0), ("erfi(1.5)", 4.584733257284427, 0.0), ("fresnel_s(0.75)", 0.20887711123338357, 0.0),
        ("fresnel_c(0.75)", 0.693525990787136, 0.0), ("fresnel_s(6)", 0.4469607612369303, 0.0), ("fresnel_c(6)", 0.4995314678555011, 0.0),
        ("fresnel_s(2.5 - 1.25*i)", -60.5021790370908, -1078.4608641679097), ("fresnel_c(2.5 - 1.25*i)", 1078.960867539829, -61.00217405676754),
        ("sin_integral(0.5)", 0.4931074180430667, 0.0), ("cos_integral(0.5)", -0.1777840788066129, 0.0), ("exp_integral_ei(0.5)", 0.4542199048631736, 0.0),
        ("sin_integral(20)", 1.54824170104344, 0.0), ("cos_integral(20)", 0.044419820845353314, 0.0), ("exp_integral_ei(20)", 25615652.664056588, 0.0),
        ("sin_integral(2.5 - 1.25*i)", 2.1255813870966143, -0.26631405882321896), ("cos_integral(2.5 - 1.25*i)", 0.3488496238976334, 0.5327896594122524),
        ("exp_integral_ei(2.5 - 1.25*i)", 4.970453235556884, -5.313603276370581), ("exp_integral_ei(-2)", -0.04890051070806112, 0.0),
        ("log_integral(1000)", 177.60965799015221, 0.0), ("bessel_j(0, 1)", 0.7651976865579666, 0.0), ("bessel_y(0, 1)", 0.08825696421567696, 0.0),
        ("bessel_i(0, 1)", 1.2660658777520084, 0.0), ("bessel_k(0, 1)", 0.42102443824070834, 0.0), ("bessel_j(1, 10)", 0.04347274616886144, 0.0),
        ("bessel_y(1, 10)", 0.24901542420695388, 0.0), ("bessel_i(1, 10)", 2670.9883037012546, 0.0),
        ("bessel_k(1, 10)", 1.8648773453825585e-05, 0.0), ("bessel_j(0.25, 3.5)", -0.2819241238465734, 0.0),
        ("bessel_y(0.25, 3.5)", 0.31805315793143407, 0.0), ("bessel_i(0.25, 3.5)", 7.293052843752776, 0.0), ("bessel_k(0.25, 3.5)", 0.019754912489177604, 0.0),
        ("bessel_j(30, 12)", 2.552259043034417e-10, 0.0), ("bessel_y(30, 12)", -45366214.38603198, 0.0), ("bessel_i(30, 12)", 2.6089856962248895e-09, 0.0),
        ("bessel_k(30, 12)", 5930950.764812562, 0.0), ("bessel_j(2, 50)", -0.05971280079425882, 0.0), ("bessel_y(2, 50)", 0.0957931687275965, 0.0),
        ("bessel_i(2, 50)", 2.816430640245194e+20, 0.0), ("bessel_k(2, 50)", 3.547931838858198e-23, 0.0),
        ("bessel_j(12.75, 7.5 - 7*i)", 0.06366502710817129, -0.33836103882093715), ("bessel_y(12.75, 7.5 - 7*i)", -0.36967223407932387, -0.1233931977779605),
        ("bessel_i(12.75, 7.5 - 7*i)", 0.19472307927165802, 0.39987712551437243), ("bessel_k(12.75, 7.5 - 7*i)", 0.052986912955109204, -0.05924152332166639),
        ("bessel_j(30, -26.5 - 22*i)", 11384.036949097834, -28349.65139287145), ("bessel_y(30, -26.5 - 22*i)", -28349.651392832235, -11384.03694937862),
        ("bessel_i(30, -26.5 - 22*i)", -287087.953018991, -630556.8236990836), ("bessel_k(30, -26.5 - 22*i)", 1980952.6850039552, -901913.4041385759),
        ("bessel_j(-2.75, 2.5 - 1.25*i)", 0.20627248741266432, 0.47917512841675086), ("bessel_y(-2.75, 2.5 - 1.25*i)", 0.6072015582927859, 0.04068694954947631),
        ("bessel_i(-2.75, 2.5 - 1.25*i)", -0.09859667765306922, -0.7031370056114745), ("bessel_k(-2.75, 2.5 - 1.25*i)", -0.0548591585380033, 0.1626095353204262),
        ("airy_ai(1)", 0.13529241631288141, 0.0), ("airy_bi(1)", 1.2074235949528713, 0.0), ("airy_ai(-5)", 0.35076100902411433, 0.0),
        ("airy_bi(-5)", -0.13836913490160058, 0.0), ("airy_ai(12)", 1.3931846888753607e-13, 0.0), ("airy_bi(12)", 329807225829.07416, 0.0),
        ("airy_ai(2.5 - 1.25*i)", -0.00992031636172842, 0.016943965569734938), ("airy_bi(2.5 - 1.25*i)", -1.3737847240184036, -4.63611577894567),
        ("airy_ai(-3.5 + 2.25*i)", -14.303265764389323, 1.2748738727799005), ("airy_bi(-3.5 + 2.25*i)", -1.2768520405131405, -14.29820300683008),
        ("elliptic_k(0.5)", 1.8540746773013719, 0.0), ("elliptic_e(0.5)", 1.3506438810476755, 0.0), ("elliptic_k(-3)", 1.0782578237498217, 0.0),
        ("elliptic_e(-3)", 2.422112055136919, 0.0), ("elliptic_k(0.99)", 3.6956373629898747, 0.0), ("elliptic_e(0.99)", 1.015993545025224, 0.0),
        ("elliptic_k(2 + 1*i)", 1.2829845888842129, 0.9093670609379804), ("elliptic_e(2 + 1*i)", 0.991052601328069, -0.8187942139560901),
        ("hypergeometric_2f1(0.5, 1.25, 2.75, 0.75)", 1.2794504269244982, 0.0), ("hypergeometric_2f1(0.5, 1.25, 2.75, -8)", 0.5105000256572255, 0.0),
        ("hypergeometric_2f1(0.5, 1.25, 2.75, 0.5 + 0.8*i)", 1.0264547228738212, 0.23503887166750645),
    ], 1e-13);
}

#[test]
fn zeta_vanishes_at_its_zeros() {
    let mut env = Runtime::new();
    for t in ["14.134725141734693", "21.022039638771555", "25.010857580145688"] {
        for source in [format!("zeta(1/2 + i*{t})"), format!("zeta(1/2 - {t}*i)")] {
            let (x, y) = complex(&mut env, &source);
            assert!(x.hypot(y) < 1e-10, "{source}: {x} + {y} I");
        }
    }
}

#[test]
fn polynomials_and_inverses_have_their_values() {
    near(&[
        ("spherical_harmonic_y(3, 2, 0.7, 1.3)", -0.2779753529533782, 0.16722903085918253),
        ("legendre_p(2, 0.3)", -0.365, 0.0), ("chebyshev_t(5, 0.3)", 0.99888, 0.0), ("hermite_h(3, 0.5)", -5.0, 0.0),
        ("lambert_w(1)", 0.5671432904097838, 0.0), ("lambert_w(10)", 1.7455280027406994, 0.0), ("lambert_w(-1, -0.2)", -2.5426413577735265, 0.0),
        ("inverse_erf(0.5)", 0.4769362762044699, 0.0), ("fibonacci(1/2)", 0.5688644810057831, 0.0),
    ], 1e-13);
    let mut env = Runtime::new();
    for k in ["", "1,", "-1,", "2,"] {
        for (z, re, im) in [("3 + 4*i", 3f64, 4f64), ("25", 25.0, 0.0), ("-0.1", -0.1, 0.0), ("-5 + 0.1*i", -5.0, 0.1), ("10**300", 1e300, 0.0)] {
            // w + log w = log z on every branch, up to whole turns: compare w = z/e^w.
            let (x, y) = complex(&mut env, &format!("lambert_w({k}{z})"));
            let (r, a) = (re.hypot(im).ln() - x, im.atan2(re) - y);
            let back = (r.exp() * a.cos() - x).hypot(r.exp() * a.sin() - y);
            assert!(back <= 1e-12 * x.hypot(y), "lambert_w({k}{z}) = {x} + {y}*i");
        }
    }
}

#[test]
fn exact_values() {
    check(&[
        ("[zeta(2), zeta(4), zeta(6)]", "[pi**2/6, pi**4/90, pi**6/945]"),
        ("zeta(2) == pi**2/6", "true"),
        ("[zeta(0), zeta(-1), zeta(-2), zeta(-3), zeta(-4), zeta(1)]", "[-1/2, -1/12, 0, 1/120, 0, complex_inf]"),
        ("[zeta(3), hurwitz_zeta(2, 1/2), hurwitz_zeta(-1, x)]", "[zeta(3), pi**2/2, -x**2/2 + x/2 - 1/12]"),
        ("[gamma(1/2), gamma(-3/2), gamma(5), gamma(-2)]", "[sqrt(pi), 4*sqrt(pi)/3, 24, complex_inf]"),
        ("[factorial(5), factorial(1/2), factorial_2(7), binomial(-3, 2), binomial(1/2, 3), pochhammer(x, 3)]", "[120, sqrt(pi)/2, 105, 6, 1/16, x*(x + 1)*(x + 2)]"),
        ("[beta(2, 3), beta(1/2, 1/2), poly_gamma(1/2), poly_gamma(1, 1)]", "[1/12, pi, -euler_gamma - 2*ln(2), pi**2/6]"),
        ("[poly_log(2, 1), poly_log(2, 1/2), poly_log(1, x)]", "[pi**2/6, pi**2/12 - ln(2)**2/2, -ln(-x + 1)]"),
        ("[erf(0), erf(-x), erf(inf), inverse_erf(1)]", "[0, -erf(x), 1, inf]"),
        ("[bessel_j(0, 0), bessel_j(-2, x), airy_ai(0)]", "[1, bessel_j(2, x), 3**(1/3)/(3*gamma(2/3))]"),
        ("[legendre_p(3, x), legendre_p(2, 1, x)]", "[5*x**3/2 - 3*x/2, -3*x*sqrt(-x**2 + 1)]"),
        ("[chebyshev_t(4, x), chebyshev_u(3, x)]", "[8*x**4 - 8*x**2 + 1, 8*x**3 - 4*x]"),
        ("[hermite_h(4, x), laguerre_l(2, x)]", "[16*x**4 - 48*x**2 + 12, x**2/2 - 2*x + 1]"),
        ("spherical_harmonic_y(2, 1, t, p)", "-sqrt(30)*e**(i*p)*cos(t)*sin(t)/(4*sqrt(pi))"),
        ("[elliptic_k(0), elliptic_k(1/2)]", "[pi/2, gamma(1/4)**2/(4*sqrt(pi))]"),
        ("[lambert_w(0), lambert_w(e), lambert_w(2*e**2), lambert_w(-1/e)]", "[0, 1, 2, -1]"),
        ("[hypergeometric_2f1(-2, 3, 1, x), hypergeometric_2f1(1/2, 1/2, 3/2, 1)]", "[6*x**2 - 6*x + 1, pi/2]"),
    ]);
}

#[test]
fn derivatives() {
    check(&[
        ("diff(erf(x), x)", "2*e**(-x**2)/sqrt(pi)"),
        ("diff(fresnel_s(x), x)", "sin(pi*x**2/2)"),
        ("diff(sin_integral(x), x)", "sinc(x)"),
        ("diff(log_integral(x), x)", "1/ln(x)"),
        ("diff(gamma(x), x)", "gamma(x)*poly_gamma(x)"),
        ("diff(lambert_w(x), x)", "lambert_w(x)/(x*(lambert_w(x) + 1))"),
        ("diff(airy_ai(x), x, 2)", "x*airy_ai(x)"),
    ]);
    // Each against a difference quotient of the function itself, through a chain rule.
    let mut env = Runtime::new();
    for f in [
        "gamma", "log_gamma", "poly_gamma", "factorial", "harmonic_number", "erf", "erfc", "erfi", "inverse_erf", "fresnel_s", "fresnel_c", "sin_integral", "cos_integral", "exp_integral_ei", "log_integral",
        "airy_ai", "airy_bi", "elliptic_k", "elliptic_e", "lambert_w",
    ] {
        let mut at = |source: String| complex(&mut env, &source).0;
        let slope = at(format!("(diff({f}(x**2), x)).eval({{x: 0.7}})"));
        let h = 1e-3;
        let mut quotient = |h: f64| (at(format!("{f}({})", (0.7 + h).powi(2))) - at(format!("{f}({})", (0.7 - h).powi(2)))) / (2.0 * h);
        let expected = (4.0 * quotient(h / 2.0) - quotient(h)) / 3.0;
        assert!((slope - expected).abs() < 1e-8 * expected.abs().max(1.0), "{f}: {slope}, not {expected}");
    }
}

#[test]
fn integrals_enclosures_and_plots_reach_the_numerics() {
    near(&[
        ("n_integrate(|x| erf(x), 0..1)", 0.4860649581122559, 0.0),
        ("n_integrate(|x| bessel_j(0, x), 0..10)", 1.0670113039567368, 0.0),
        ("n_integrate(|x| gamma(x + 1), 0..1)", 0.9227459506806306, 0.0),
        ("n_integrate(|x| airy_ai(x), 0..2)", 0.3125327557806797, 0.0),
        ("n_integrate(|x| zeta(x), 2..4)", 2.499321012443075, 0.0),
        ("n_integrate(|x| elliptic_k(x), 0..1/2)", 0.847213084793979, 0.0),
    ], 1e-11);
    let mut env = Runtime::new();
    for (source, value) in [("erf(1/2)", 0.5204998778130465), ("gamma(5/2)", 1.329340388179137), ("bessel_j(0, 1)", 0.7651976865579666), ("fresnel_s(3/4)", 0.20887711123338357), ("elliptic_k(1/2)", 1.8540746773013719)] {
        let e = syntax::formula(source).unwrap();
        let around = enclose(&e).unwrap_or_else(|| panic!("{source} has no enclosure"));
        assert!(around.contains(value) && around.hi() - around.lo() < 1e-9, "{source}: {around:?}");
    }
    let f = syntax::formula("bessel_j(0, x) + erf(x)").unwrap();
    let program = NumProg::compile(&[f], &[SymId::new("x")]).unwrap();
    assert!((program.eval::<f64>(&[1.0]) - 1.6078984795076815).abs() < 1e-14);
    let Ok(Expr::Graphic(g)) = env.value_of("plot(|x| bessel_j(0, x), 0..20)") else { panic!("no picture") };
    let Graphic::D2(g) = &*g else { panic!("no flat picture") };
    assert!(g.curves()[0].gaps.is_empty());
}

#[test]
fn primes_and_factors() {
    check(&[
        ("factor_integer(2**64 + 1)", "[[274177, 1], [67280421310721, 1]]"),
        ("factor_integer(2**101 - 1)", "[[7432339208719, 1], [341117531003194129, 1]]"),
        ("factor_integer((10**9 + 7)**3)", "[[1000000007, 3]]"),
        ("factor_integer((2**31 - 1)**2*(2**89 - 1)*360)", "[[2, 3], [3, 2], [5, 1], [2147483647, 2], [618970019642690137449562111, 1]]"),
        ("[factor_integer(-360), factor_integer(3/8)]", "[[[-1, 1], [2, 3], [3, 2], [5, 1]], [[2, -3], [3, 1]]]"),
        ("[is_prime(2**127 - 1), is_prime(2**521 - 1), is_prime(561), is_prime(2**128 + 1), is_prime(3215031751)]", "[true, true, false, false, false]"),
        ("[prime_pi(1000), prime_pi(10**7), prime_pi(10**9)]", "[168, 664579, 50847534]"),
        ("[prime(1000), prime(100000), next_prime(100), next_prime(100, -1), next_prime(10**30)]", "[7919, 1299709, 101, 97, 1000000000000000000000000000057]"),
        ("[divisors(28), divisor_sigma(1, 28), divisor_sigma(-1, 6)]", "[[1, 2, 4, 7, 14, 28], 56, 2]"),
        ("[euler_phi(36), moebius_mu(30), moebius_mu(12), carmichael_lambda(561)]", "[12, -1, 0, 80]"),
        ("[extended_gcd(240, 46), power_mod(2, 100, 1000007), power_mod(3, -1, 7), modular_inverse(3, 11)]", "[[2, [-9, 47]], 698635, 5, 4]"),
        ("[chinese_remainder([2, 3, 2], [3, 5, 7]), chinese_remainder([3, 5], [4, 6]), jacobi_symbol(1001, 9907)]", "[23, 11, -1]"),
        ("modular_inverse(2, 4)", "error: 2 has no inverse modulo 4: both are multiples of 2"),
    ]);
}

#[test]
fn digits_fractions_and_the_spiral() {
    check(&[
        ("[integer_digits(1234), integer_digits(5, 2, 8), from_digits([1, 0, 1, 0], 2)]", "[[1, 2, 3, 4], [0, 0, 0, 0, 0, 1, 0, 1], 10]"),
        ("digit_count(1223334444)", "[1, 2, 3, 4, 0, 0, 0, 0, 0, 0]"),
        ("continued_fraction(pi, 20)", "[3, 7, 15, 1, 292, 1, 1, 1, 2, 1, 3, 1, 14, 2, 1, 1, 2, 2, 2, 2]"),
        ("[continued_fraction(47/17), continued_fraction(sqrt(23))]", "[[2, 1, 3, 4], [4, [1, 3, 1, 8]]]"),
        ("continued_fraction((3 - sqrt(7))/5)", "[0, 14, [8, 1, 2, 1, 8, 13]]"),
        ("[from_continued_fraction([4, [1, 3, 1, 8]]), from_continued_fraction([3, 7, 15, 1])]", "[sqrt(23), 355/113]"),
        ("ulam_spiral(5)", "[[1, 0, 0, 0, 1], [0, 1, 0, 1, 0], [1, 0, 0, 1, 1], [0, 1, 0, 0, 0], [0, 0, 1, 0, 0]]"),
    ]);
    // The spiral walked one cell at a time, right first and then up.
    let mut env = Runtime::new();
    let spiral = rows(&mut env, "ulam_spiral(11)");
    let (mut x, mut y, mut n) = (5usize, 5usize, 1u32);
    let prime = |n: u32| n > 1 && (2..n).take_while(|d| d * d <= n).all(|d| n % d != 0);
    let mut turns = [(1, 0), (0, -1), (-1, 0), (0, 1)].iter().cycle();
    'walk: for leg in 2.. {
        let (dx, dy) = turns.next().unwrap();
        for _ in 0..leg / 2 {
            assert_eq!(spiral[y][x], prime(n) as i64, "{n}");
            if n == 121 {
                break 'walk;
            }
            (x, y, n) = (x.wrapping_add_signed(*dx), y.wrapping_add_signed(*dy), n + 1);
        }
    }
    assert_eq!(spiral.iter().flatten().sum::<i64>(), 30);
}

#[test]
fn counting() {
    check(&[
        ("fibonacci(1000)", "43466557686937456435688527675040625802564660517371780402481729089536555417949051890403879840079255169295922593080322634775209689623239873322471161642996440906533187938298969649928516003704476137795166849228875"),
        ("[fibonacci(-6), lucas_l(10), lucas_l(-5)]", "[-8, 123, -11]"),
        ("[partitions_p(100), partitions_p(200)]", "[190569292, 3972999029388]"),
        ("[stirling_s1(5, 2), stirling_s2(5, 2), bell_b(10), catalan_number(10)]", "[-50, 15, 115975, 16796]"),
        ("[bernoulli_b(20), bernoulli_b(1), bernoulli_b(2, x), euler_e(10)]", "[-174611/330, -1/2, x**2 - x + 1/6, -50521]"),
        ("[harmonic_number(10), harmonic_number(5, 2)]", "[7381/2520, 5269/3600]"),
        ("subsets([a, b, c])", "[[], [a], [b], [c], [a, b], [a, c], [b, c], [a, b, c]]"),
        ("[permutations([a, a, b]), permutations([a, b, c], [2])]", "[[[a, a, b], [a, b, a], [b, a, a]], [[a, b], [a, c], [b, a], [b, c], [c, a], [c, b]]]"),
        ("[tuples([0, 1], 2), tuples([[a, b], [1, 2]])]", "[[[0, 0], [0, 1], [1, 0], [1, 1]], [[a, 1], [a, 2], [b, 1], [b, 2]]]"),
        ("[integer_partitions(5, 2), integer_partitions(6, [3])]", "[[[5], [4, 1], [3, 2]], [[4, 1, 1], [3, 2, 1], [2, 2, 2]]]"),
        ("length(integer_partitions(20)) == partitions_p(20)", "true"),
    ]);
}

#[test]
fn cellular_automata() {
    let mut env = Runtime::new();
    let rule30 = rows(&mut env, "cellular_automaton(30, [[1], 0], 20)");
    assert!(rule30.len() == 21 && rule30.iter().all(|row| row.len() == 41));
    assert_eq!(rule30.iter().map(|row| row[20]).collect::<Vec<_>>(), [1, 1, 0, 1, 1, 1, 0, 0, 1, 1, 0, 0, 0, 1, 0, 1, 1, 0, 0, 1, 0]);
    // Rule 110 against its table, on a ring and on an endless row.
    let ring = rows(&mut env, "cellular_automaton(110, [0, 0, 1, 0, 1, 1, 0, 0, 0, 1], 40)");
    for pair in ring.windows(2) {
        let n = pair[0].len();
        for i in 0..n {
            let pattern = 4 * pair[0][(i + n - 1) % n] + 2 * pair[0][i] + pair[0][(i + 1) % n];
            assert_eq!(pair[1][i], 110 >> pattern & 1);
        }
    }
    check(&[
        ("cellular_automaton(1, [[1], 0], 2)", "[[0, 0, 1, 0, 0], [1, 0, 0, 0, 1], [0, 0, 1, 0, 0]]"),
        ("cellular_automaton([777, [3, 1], 1], [[1], 0], 3)", "[[0, 0, 0, 1, 0, 0, 0], [0, 0, 1, 1, 1, 0, 0], [0, 1, 2, 1, 2, 1, 0], [1, 1, 0, 0, 0, 1, 1]]"),
    ]);
    // A glider is itself again after 4 steps, one cell down and to the right; on a ring of 6 it is home after 24.
    let glider = "[[0, 1, 0, 0, 0, 0], [0, 0, 1, 0, 0, 0], [1, 1, 1, 0, 0, 0], [0, 0, 0, 0, 0, 0], [0, 0, 0, 0, 0, 0], [0, 0, 0, 0, 0, 0]]";
    let start = rows(&mut env, glider);
    let after = |env: &mut Runtime, t: usize| rows(env, &format!("cellular_automaton(\"life\", {glider}, {t})"));
    let moved = after(&mut env, 4);
    for (y, row) in moved.iter().enumerate() {
        for (x, cell) in row.iter().enumerate() {
            assert_eq!(*cell, start[(y + 5) % 6][(x + 5) % 6]);
        }
    }
    assert!((1..4).all(|t| after(&mut env, t) != moved));
    assert_eq!(after(&mut env, 24), start);
}

#[test]
fn rewriting_machines() {
    check(&[
        ("substitution_system([rule(\"A\", \"AB\"), rule(\"B\", \"A\")], \"A\", 4)", "[\"A\", \"AB\", \"ABA\", \"ABAAB\", \"ABAABABA\"]"),
        ("substitution_system([rule(0, [0, 1]), rule(1, [1, 0])], [0], 3)", "[[0], [0, 1], [0, 1, 1, 0], [0, 1, 1, 0, 1, 0, 0, 1]]"),
        ("turing_machine(596440, 1, 5)", "[[1, [0, 0, 0], 2], [2, [0, 1, 0], 3], [1, [0, 1, 2], 2], [1, [0, 2, 2], 1], [2, [1, 2, 2], 2], [1, [1, 0, 2], 3]]"),
        ("turing_machine(2506, [1, [0, 1, 1]], 3)", "[[1, [0, 1, 1], 1], [2, [1, 1, 1], 2], [1, [1, 0, 1], 3], [2, [1, 0, 0], 2]]"),
    ]);
    // The two-state busy beaver writes four ones and halts after 6 steps.
    let r = Runtime::new().run("last(turing_machine([rule([1, 0], [2, 1, 1]), rule([1, 1], [2, 1, -1]), rule([2, 0], [1, 1, -1]), rule([2, 1], [3, 1, 1])], 1, 10))").unwrap();
    assert_eq!(r.expr.to_string(), "[3, [1, 1, 1, 1], 3]");
    assert!(r.diagnostics[0].contains("halts after 6 steps"), "{:?}", r.diagnostics);
}

#[test]
fn hypergraphs() {
    let rule = "rule([[x, y], [x, z]], [[x, z], [x, w], [y, w], [z, w]]), [[1, 2], [1, 3]]";
    let mut env = Runtime::new();
    let mut whole_of = |source: String| whole(&env.value_of(&source).unwrap());
    assert_eq!(whole_of(format!("hypergraph_evolve({rule}, 5, \"edge_counts\")")), [2, 4, 6, 10, 18, 32]);
    assert_eq!(whole_of(format!("hypergraph_evolve({rule}, 5, \"vertex_counts\")")), [3, 4, 5, 7, 11, 18]);
    let edges = whole_of(format!("last(hypergraph_evolve({rule}, 5))"));
    assert_eq!((edges.len(), edges.iter().max()), (64, Some(&18)));
    check(&[
        (&format!("hypergraph_evolve({rule}, 2)"), "[[[1, 2], [1, 3]], [[1, 3], [1, 4], [2, 4], [3, 4]], [[2, 4], [3, 4], [1, 4], [1, 5], [3, 5], [4, 5]]]"),
        ("hypergraph_step(rule([[x, y]], [[x, y], [y, z]]), [[1, 1]])", "[[1, 1], [1, 2]]"),
        ("hypergraph_edges([[1, 2, 3], [4], [5, 6]])", "[[1, 2], [1, 3], [2, 3], [4, 4], [5, 6]]"),
    ]);
    // A ball of radius r holds 2 r + 1 points of a ring, and 2 r^2 + 2 r + 1 of a square lattice.
    near(&[
        ("hypergraph_dimension(table(|i| [i, modulo(i, 64) + 1], 1..=64), 4)", (17f64 / 9.0).log2(), 0.0),
        ("hypergraph_dimension(flatten(table(|i, j| [[20*i + j, 20*i + modulo(j + 1, 20)], [20*i + j, 20*modulo(i + 1, 20) + j]], 0..=19, 0..=19), 2), 4)", (145f64 / 41.0).log2(), 0.0),
    ], 1e-12);
}

#[test]
fn long_work_stops() {
    let mut env = Runtime::new();
    let r = env.run("hypergraph_evolve(rule([[x, y]], [[x, y], [y, z]]), [[1, 1]], 40, \"edge_counts\")").unwrap();
    assert_eq!(whole(&r.expr).len(), 19);
    assert!(r.diagnostics[0].starts_with("stopped after 18 of 40 steps"), "{:?}", r.diagnostics);
    env.env_mut().fuel_limit = 100_000;
    for source in ["factor_integer(2**128 + 1)", "cellular_automaton(30, [[1], 0], 10**6)", "permutations(range(12))", "partitions_p(10**9)", "tuples([0, 1], 60)", "ulam_spiral(10**6)"] {
        let r = env.value_of(source);
        assert!(r.as_ref().is_err_and(MathsError::is_stop) || r.is_ok_and(|e| e.to_string().starts_with(&source[..5])), "{source}");
    }
    // Another thread stops a factorisation that would run for minutes.
    env.env_mut().fuel_limit = u64::MAX;
    let flag = env.stop_handle();
    let stop = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(20));
        flag.stop();
    });
    assert_eq!(env.value_of("factor_integer((2**127 - 1)*(2**107 - 1))"), Err(MathsError::Cancelled));
    stop.join().unwrap();
}
