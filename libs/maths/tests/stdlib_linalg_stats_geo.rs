//! Linear algebra, signals, statistics, optimisation, graphs and geodesy, as a reader types them.

use makepad_maths_core::stdlib::graph::{spring_layout_2d, spring_layout_3d};
use makepad_maths_core::{Expr, Runtime};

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

/// Compares numbers, or those of quantities in their unit, `(input, value, absolute tolerance)`.
fn near(cases: &[(&str, f64, f64)]) {
    let mut env = Runtime::new();
    let mut wrong = String::new();
    for (input, expected, tolerance) in cases {
        let got = env.value_of(input);
        let x = got.as_ref().ok().and_then(|e| match e {
            Expr::Quantity(q) => Some(q.value.to_f64()),
            e => e.to_f64(),
        });
        if !x.is_some_and(|x| (x - expected).abs() <= *tolerance) {
            wrong += &format!("\n{input}\n     got {got:?}\n  wanted {expected}");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

#[test]
fn exact_linear_algebra() {
    check(&[
        ("dot([1, 2, 3], [4, 5, 6])", "32"),
        ("dot([[1, 2], [3, 4]], [x, y])", "[x + 2*y, 3*x + 4*y]"),
        ("dot([[1, 2], [3, 4]], [[0, 1], [1, 0]], [1, 1])", "[3, 7]"),
        ("dot([3*u.N, 4*u.N], [2*u.m, 1*u.m])", "qty(10, \"J\")"),
        ("cross([1, 0, 0], [0, 1, 0])", "[0, 0, 1]"),
        ("norm([3, 4])", "5"),
        ("norm([1, 1])", "sqrt(2)"),
        ("norm([1, -2, 3], 1) + norm([1, -7, 3], inf)", "13"),
        ("norm([[1, 2], [3, 4]], \"frobenius\")", "sqrt(30)"),
        ("normalize([3, 4])", "[3/5, 4/5]"),
        ("tr([[1, 2], [3, 4]])", "5"),
        ("diagonal([[1, 2], [3, 4]])", "[1, 4]"),
        ("diagonal([[1, 2, 3], [4, 5, 6]], 1)", "[2, 6]"),
        ("identity_matrix(2)", "[[1, 0], [0, 1]]"),
        ("x*identity_matrix(2)", "[[x, 0], [0, x]]"),
        ("diagonal_matrix([a, b])", "[[a, 0], [0, b]]"),
        ("diagonal_matrix([1, 2], -1)", "[[0, 0, 0], [1, 0, 0], [0, 2, 0]]"),
        ("kronecker_product([[1, 2]], [[1], [x]])", "[[1, 2], [x, 2*x]]"),
        ("tensor_contract([[[1, 2], [3, 4]], [[5, 6], [7, 8]]], [[1, 3]])", "[7, 11]"),
        ("conjugate_transpose([[1, 2*i]])", "[[1], [-2*i]]"),
        ("det([[1, 2], [3, 4]])", "-2"),
        ("det([[a, b], [c, d]])", "a*d - b*c"),
        ("det(table(|i, j| 1/(i + j - 1), 1..=6, 1..=6))", "1/186313420339200000"),
        ("det([[0, 1, 2], [1, 0, 3], [4, -3, 8]])", "-2"),
        ("det([[1, 2, 3], [4, 5, 6], [7, 8, 9]])", "0"),
        ("inverse([[1, 2], [3, 4]])", "[[-2, 1], [3/2, -1/2]]"),
        ("inverse([[1, 2], [2, 4]])", "error: the matrix is singular: it has no inverse"),
        ("simplify(dot([[a, 1], [1, b]], inverse([[a, 1], [1, b]])))", "[[1, 0], [0, 1]]"),
        ("linear_solve([[2, 1], [1, 3]], [3, 5])", "[4/5, 7/5]"),
        ("linear_solve([[1, 1], [1, 1]], [1, 2])", "linear_solve([[1, 1], [1, 1]], [1, 2]) (the equations contradict each other: there is no solution)"),
        ("row_reduce([[1, 2, 3], [4, 5, 6], [7, 8, 9]])", "[[1, 0, -1], [0, 1, 2], [0, 0, 0]]"),
        ("null_space([[1, 2, 3], [4, 5, 6], [7, 8, 9]])", "[[1, -2, 1]]"),
        ("null_space([[1, 0], [0, 1]])", "[]"),
        ("matrix_rank([[1, 2, 3], [4, 5, 6], [7, 8, 9]])", "2"),
        ("lu_decomposition([[1, 2], [3, 4]])", "[[[1, 2], [3, -2]], [1, 2], 0]"),
        ("cholesky_decomposition([[4, 2], [2, 3]])", "[[2, 1], [0, sqrt(2)]]"),
        ("pseudo_inverse([[1, 2], [2, 4]])", "[[1/25, 2/25], [2/25, 4/25]]"),
        ("least_squares([[1, 1], [1, 2], [1, 3]], [1, 2, 2])", "[2/3, 1/2]"),
        ("eigenvalues([[2, 1], [1, 2]])", "[3, 1]"),
        ("eigenvalues([[0, 1], [-1, 0]])", "[i, -i]"),
        ("eigenvalues([[1, 1], [1, 0]])", "[1/2 + sqrt(5)/2, 1/2 - sqrt(5)/2]"),
        ("eigenvalues([[2, 0, 0], [0, 3, 4], [0, 4, 9]])", "[11, 2, 1]"),
        ("eigenvalues([[a, b], [0, a]])", "[a, a]"),
        ("eigenvectors([[2, 1], [1, 2]])", "[[1, 1], [-1, 1]]"),
        ("eigenvectors([[1, 1], [0, 1]])", "[[1, 0], [0, 0]]"),
        ("characteristic_polynomial([[1, 2], [3, 4]], x)", "x**2 - 5*x - 2"),
        ("matrix_power([[1, 1], [1, 0]], 50)[0][1]", "12586269025"),
        ("matrix_power([[1, 2], [3, 4]], -1)", "[[-2, 1], [3/2, -1/2]]"),
        ("matrix_exp([[0, t], [0, 0]])", "[[1, t], [0, 1]]"),
        ("matrix_exp([[1, 0], [0, 2]])", "[[e, 0], [0, e**2]]"),
    ]);
}

#[test]
fn numeric_linear_algebra() {
    let mut env = Runtime::new();
    env.run("m = n([[4, 1, -2, 2], [1, 2, 0, 1], [-2, 3, 3, -2], [2, 1, -2, -1], [1, 7, 2, 5]])").unwrap();
    env.run("s = n([[4, 1, -2, 2], [1, 2, 0, 1], [-2, 0, 3, -2], [2, 1, -2, -1]])").unwrap();
    env.run("g = n(table(|i, j| sin(3*i + j**2) + when(i == j, 1, 0), 1..=12, 1..=12))").unwrap();
    env.run("h = n([[1, 2 + i, 0], [3*i, -1, 1], [2, 1 - i, i]])").unwrap();
    env.run("p = dot(transpose(g), g)").unwrap();
    env.run("fn size(x) { max(abs(flatten([x]))) }").unwrap();
    // Each is a residual.
    let zeros = [
        "dot(conjugate_transpose(qr_decomposition(m)[0]), qr_decomposition(m)[1]) - m",
        "dot(qr_decomposition(h)[0], conjugate_transpose(qr_decomposition(h)[0])) - identity_matrix(3)",
        "let d = singular_value_decomposition(m)\ndot(d[0], d[1], transpose(d[2])) - m",
        "let d = singular_value_decomposition(transpose(m))\ndot(d[0], d[1], transpose(d[2])) - transpose(m)",
        "let d = singular_value_decomposition(h)\ndot(d[0], d[1], conjugate_transpose(d[2])) - h",
        "let d = singular_value_decomposition(g)\ndot(transpose(d[0]), d[0]) - identity_matrix(12)",
        // Rank 2 of 3: the third left vector completes the basis.
        "let d = singular_value_decomposition(n([[1, 2, 3], [4, 5, 6], [7, 8, 9]]))\ndot(transpose(d[0]), d[0]) - identity_matrix(3)",
        "let d = lu_decomposition(g)\ndot(table(|i, j| when(i > j, d[0][i - 1][j - 1], when(i == j, 1, 0)), 1..=12, 1..=12), table(|i, j| when(i <= j, d[0][i - 1][j - 1], 0), 1..=12, 1..=12)) - table(|i| g[d[1][i - 1] - 1], 1..=12)",
        "let u = cholesky_decomposition(p)\ndot(transpose(u), u) - p",
        "dot(inverse(g), g) - identity_matrix(12)",
        "dot(h, inverse(h)) - identity_matrix(3)",
        "dot(g, linear_solve(g, range(12))) - range(12)",
        "dot(m, pseudo_inverse(m), m) - m",
        "dot(transpose(m), dot(m, least_squares(m, [1, 2, 3, 4, 5])) - [1, 2, 3, 4, 5])",
        "let w = n([[1, 2, 0, 1], [0, 1, 1, 1]])\ndot(w, transpose(null_space(w)))",
        // A symmetric, a general and a complex matrix: m.v == value v.
        "let d = eigensystem(s)\ntable(|i| dot(s, d[1][i - 1]) - d[0][i - 1]*d[1][i - 1], 1..=4)",
        "let d = eigensystem(g)\ntable(|i| dot(g, d[1][i - 1]) - d[0][i - 1]*d[1][i - 1], 1..=12)",
        "let d = eigensystem(h)\ntable(|i| dot(h, d[1][i - 1]) - d[0][i - 1]*d[1][i - 1], 1..=3)",
        "total(eigenvalues(g)) - tr(g)",
        "total(eigenvalues(h)) - tr(h)",
        "eigenvalues(g) - eigensystem(g)[0]",
        "dot(matrix_exp(g), matrix_exp(-g)) - identity_matrix(12)",
        "matrix_exp(n([[0, -pi], [pi, 0]])) + identity_matrix(2)",
        "let r = matrix_power(p, 1/2)\ndot(r, r) - p",
        "fourier_matrix(5)[1] - table(|k| n(exp(2*pi*i*k/5)/sqrt(5)), 0..=4)",
    ];
    for z in zeros {
        let (lets, last) = z.rsplit_once('\n').unwrap_or(("", z));
        let got = env.value_of(&format!("{lets}\nsize({last})"));
        assert!(got.as_ref().is_ok_and(|x| x.to_f64().is_some_and(|x| x < 1e-12)), "{z}: {got:?}");
    }
    // Exact conjugates, and a real matrix's real vectors.
    assert_eq!(env.value_of("let v = eigenvalues(n([[1, -2, 0], [2, 1, 0], [0, 0, 1/2]]))\nv[0] == conj(v[1])").unwrap().to_string(), "true");
    near(&[
        ("norm(eigenvalues(n([[1, -2, 0], [2, 1, 0], [0, 0, 1/2]])) - [1 + 2*i, 1 - 2*i, 1/2])", 0.0, 1e-14),
        ("det(n([[2, 1], [1, 3]]))", 5.0, 1e-14),
        ("norm(n([[3, 0], [4, 5]]))", 45f64.sqrt(), 1e-14),
        ("norm(n([3*10**200, 4*10**200]))/10**200", 5.0, 1e-14),
        ("matrix_rank(n([[1, 2, 3], [4, 5, 6], [7, 8, 9]]))", 2.0, 0.0),
        // The smallest singular value of Hilbert's matrix of size 6.
        ("last(singular_value_list(n(table(|i, j| 1/(i + j - 1), 1..=6, 1..=6))))", 1.0827994845655498e-7, 1e-16),
        ("characteristic_polynomial(n([[1, 2], [3, 4]]), 2)", -8.0, 1e-13),
    ]);
}

#[test]
fn signals() {
    check(&[
        ("moving_average([1, 2, 4, 7], 2)", "[3/2, 3, 11/2]"),
        ("list_convolve([1, 1], [1, 2, 3])", "[3, 5]"),
        ("let s = short_time_fourier(n(range(64)), 16, 8)\n[length(s), length(s[0])]", "[7, 9]"),
    ]);
    let mut env = Runtime::new();
    // Prime, prime and power of 2 lengths, and one of each kind against the sum itself.
    env.run("fn wave(m) { table(|k| n(sin(k*k/3) + i*cos(5*k)), 1..=m) }").unwrap();
    let zeros = [
        "inverse_fourier(fourier(wave(17))) - wave(17)",
        "inverse_fourier(fourier(wave(64))) - wave(64)",
        "inverse_fourier(fourier(wave(127))) - wave(127)",
        "fourier(wave(17)) - dot(fourier_matrix(17), wave(17))",
        "fourier(wave(64)) - dot(fourier_matrix(64), wave(64))",
        "inverse_fourier_dct(fourier_dct(re(wave(21)))) - re(wave(21))",
        "list_convolve([1, 2, 3], n(range(6)), 1) - inverse_fourier(fourier(n([1, 2, 3, 0, 0, 0]))*fourier(n(range(6))))*n(sqrt(6))",
    ];
    for z in zeros {
        let size = env.value_of(&format!("norm({z})")).unwrap().to_f64().unwrap();
        assert!(size < 1e-12, "{z}: {size}");
    }
    near(&[
        // The slow wave stays and the fast one goes, away from the ends.
        ("norm(take(lowpass_filter(n(table(|k| sin(k/10) + sin(5*k/2), 1..=400)), 1), [100, 300]) - n(table(|k| sin(k/10), 100..=300)))/n(sqrt(201))", 0.0, 1e-2),
        ("norm(take(highpass_filter(n(table(|k| sin(k/10) + sin(5*k/2), 1..=400)), 1), [100, 300]) - n(table(|k| sin(5*k/2), 100..=300)))/n(sqrt(201))", 0.0, 1e-2),
        ("total(gaussian_filter(n(table(|k| when(k == 20, 1, 0), 1..=40)), 2))", 1.0, 1e-12),
    ]);
}

#[test]
fn distributions() {
    check(&[
        ("pdf(normal_distribution(m, s), x)", "sqrt(2)*e**(-(x - m)**2/(2*s**2))/(2*sqrt(pi)*s)"),
        ("pdf(poisson_distribution(3), 2)", "9*e**(-3)/2"),
        ("pdf(binomial_distribution(10, 1/2), 3)", "15/128"),
        ("[mean(normal_distribution(m, s)), variance(normal_distribution(m, s)), standard_deviation(normal_distribution(1, 2))]", "[m, s**2, 2]"),
        ("[mean(poisson_distribution(l)), variance(poisson_distribution(l)), skewness(poisson_distribution(4))]", "[l, l, 1/2]"),
        ("[mean(student_t_distribution(1)), variance(student_t_distribution(2)), variance(student_t_distribution(5))]", "[nan, inf, 5/3]"),
        ("[mean(gamma_distribution(a, b)), variance(gamma_distribution(a, b)), mean(beta_distribution(2, 3)), variance(beta_distribution(2, 3))]", "[a*b, a*b**2, 2/5, 1/25]"),
        ("[mean(uniform_distribution([1, 4])), cdf(uniform_distribution([1, 4]), 2), mean(geometric_distribution(1/4)), variance(discrete_uniform_distribution([1, 6]))]", "[5/2, 1/3, 3, 35/12]"),
        ("[mean(pareto_distribution(1, 3)), kurtosis(exponential_distribution(2)), mean(cauchy_distribution(0, 1))]", "[3/2, 9, nan]"),
        ("[cdf(normal_distribution(), 0), cdf(normal_distribution(), 1), mean(weibull_distribution(2, 1))]", "[1/2, erfc(-sqrt(2)/2)/2, sqrt(pi)/2]"),
        ("inverse_cdf(poisson_distribution(3), [0, 1/2, 1])", "[0, 3, inf]"),
        ("pdf(normal_distribution(0, -1), 1)", "error: normal_distribution(0, -1): a parameter is out of its range"),
    ]);
    near(&[
        ("n(cdf(normal_distribution(), 1.96))", 0.9750021048517795, 1e-15),
        // Relative accuracy in the far tail.
        ("n(cdf(normal_distribution(), -10))/7.619853024160526", 1e-24, 1e-37),
        ("inverse_cdf(normal_distribution(), 0.975)", 1.959963984540054, 1e-14),
        ("cdf(poisson_distribution(3), 2)", 8.5 * (-3f64).exp(), 1e-15),
        ("cdf(student_t_distribution(5), 2)", 0.9490302605850709, 1e-14),
        ("inverse_cdf(student_t_distribution(5), 0.975)", 2.570581835636314, 1e-13),
        ("cdf(gamma_distribution(2, 3), 4)", 1.0 - (7.0 / 3.0) * (-4f64 / 3.0).exp(), 1e-15),
        ("cdf(beta_distribution(2, 3), 0.4)", 0.5248, 1e-15),
        ("inverse_cdf(beta_distribution(2, 3), 0.5248)", 0.4, 1e-14),
        ("cdf(chi_square_distribution(2), 3)", 1.0 - (-1.5f64).exp(), 1e-15),
        ("n(mean(weibull_distribution(2, 1)))", std::f64::consts::PI.sqrt() / 2.0, 1e-15),
        ("n(entropy(gamma_distribution(2, 3)))", 2.6758279535696463, 1e-14),
        ("entropy(binomial_distribution(2, 1/2))", 1.5 * 2f64.ln(), 1e-14),
    ]);
    // The inverse of every distribution, and its density as the slope of the share.
    let mut env = Runtime::new();
    for d in [
        "normal_distribution(1, 2)", "uniform_distribution([1, 4])", "exponential_distribution(2)", "gamma_distribution(1/2, 3)", "beta_distribution(1/2, 3)", "chi_square_distribution(4)",
        "student_t_distribution(3)", "cauchy_distribution(1, 2)", "log_normal_distribution(0, 1/2)", "weibull_distribution(2, 1)", "pareto_distribution(1, 3)",
    ] {
        for p in ["0.001", "0.3", "0.5", "0.99"] {
            let mut value = |source: String| env.value_of(&source).unwrap().to_f64().unwrap();
            let x = value(format!("n(inverse_cdf({d}, {p}))"));
            let share = value(format!("n(cdf({d}, {x:?}))"));
            assert!((share - p.parse::<f64>().unwrap()).abs() < 1e-13, "{d} {p}: {share}");
            let h = 1e-5 * x.abs().max(1e-6);
            let slope = (value(format!("n(cdf({d}, {:?}))", x + h)) - value(format!("n(cdf({d}, {:?}))", x - h))) / (2.0 * h);
            let density = value(format!("n(pdf({d}, {x:?}))"));
            assert!((slope / density - 1.0).abs() < 1e-5, "{d} {p}: {slope} {density}");
        }
    }
}

#[test]
fn data_and_random_numbers() {
    check(&[
        ("[mean([1, 2, 4]), variance([1, 2, 4]), median([5, 1, 3, 2]), kurtosis([1, 2, 4, 9])]", "[7/3, 7/3, 5/2, 2]"),
        ("[mean([[1, 2], [3, 5]]), variance([a, b])]", "[[2, 7/2], a**2/2 + b**2/2 - a*b]"),
        ("quantile([1, 2, 3, 4, 5], [1/4, 1/2, 1])", "[2, 3, 5]"),
        ("[correlation([1, 2, 3], [2, 4, 6]), covariance([[1, 2], [2, 4], [3, 7]])]", "[1, [[1, 5/2], [5/2, 19/3]]]"),
        ("histogram_list([1, 2, 2, 3, 5], 4)", "[[1, 2, 3, 4, 5], [1, 2, 1, 1]]"),
        ("histogram_list([1, 2, 2, 3, 5], [0, 6, 2])", "[[0, 2, 4, 6], [1, 3, 1]]"),
        ("[tally([a, b, a]), sort_by([3, -1, 2], abs)]", "[[[a, 2], [b, 1]], [-1, 2, 3]]"),
        ("seed_random(7)\nu = [random_real([2, 3], 4), random_integer([1, 6], [2, 3]), random_variate(gamma_distribution(2, 1), 3)]\nseed_random(7)\nu == [random_real([2, 3], 4), random_integer([1, 6], [2, 3]), random_variate(gamma_distribution(2, 1), 3)]", "true"),
        ("sort(map(first, tally(random_integer([1, 6], 300))))", "[1, 2, 3, 4, 5, 6]"),
    ]);
    // Means and variances of samples, within five standard errors.
    let mut env = Runtime::new();
    for d in [
        "normal_distribution(1, 2)", "poisson_distribution(3)", "poisson_distribution(300)", "binomial_distribution(100, 1/3)", "beta_distribution(2, 3)", "gamma_distribution(1/2, 3)",
        "student_t_distribution(9)", "geometric_distribution(1/4)", "discrete_uniform_distribution([1, 6])",
    ] {
        let n = 4000.0f64;
        let mut value = |source: String| env.value_of(&source).unwrap().to_f64().unwrap();
        value(format!("seed_random(1)\nv = n(random_variate({d}, 4000))\n0"));
        let (mean, variance, tails) = (value(format!("n(mean({d}))")), value(format!("n(variance({d}))")), value(format!("n(kurtosis({d}))")));
        assert!((value("mean(v)".into()) - mean).abs() < 5.0 * (variance / n).sqrt(), "{d}");
        assert!((value("variance(v)".into()) / variance - 1.0).abs() < 5.0 * ((tails - 1.0) / n).sqrt(), "{d}");
    }
}

#[test]
fn least_values_and_fits() {
    near(&[
        ("find_root(|x| cos(x) == x, 1)", 0.7390851332151607, 1e-15),
        ("find_root(|x, y| [x**2 + y**2 == 1, y == x], 1, 1).y", 0.5f64.sqrt(), 1e-15),
        ("find_minimum(|x| x*cos(x), 2).at", 3.4256184594817283, 1e-13),
        ("find_minimum(|x| x**4 - 3*x**2 + x, -3..3).value", -3.513905038934789, 1e-13),
        ("find_minimum(|x, y| (1 - x)**2 + 100*(y - x**2)**2, -1.2, 1).at.x", 1.0, 1e-8),
        ("find_minimum(|x, y| (1 - x)**2 + 100*(y - x**2)**2, -2..1/2, -2..2).at.y", 0.25, 1e-8),
        // A crease, where there are no slopes to follow.
        ("find_minimum(|x, y| abs(x - 1) + abs(y + 2), 0, 0).value", 0.0, 1e-9),
        ("find_maximum(|x| sin(x)*e**(-x/10), 1).value", 0.8589127507683367, 1e-13),
        ("find_fit(table(|t| [t, 5/2*e**(-13/10*t)], (0..=3).step(1/4)), |t, a, k| a*e**(-k*t)).k", 1.3, 1e-10),
        ("abs(find_fit(table(|t| [t, 2*sin(3*t + 1/2)], (0..=4).step(1/10)), |t, a, w, p| a*sin(w*t + p)).w)", 3.0, 1e-9),
        ("find_fit([1, 3, 5, 7], |x, a, b| a*x + b).b", -1.0, 1e-12),
        ("fit([[0, 1], [1, 2], [2, 5], [3, 10]], |x| [1, x, x**2])(4)", 17.0, 1e-11),
        ("linear_model_fit([[0, 1], [1, 0], [3, 2], [5, 4]], |x| x)(2)", 93.0 / 59.0, 1e-13),
        ("linear_model_fit([[0, 1], [1, 0], [3, 2], [5, 4]], |x| x)(\"r_squared\")", 0.814043583535109, 1e-13),
        // A natural spline: 11/5 between the middle knots of x^2.
        ("interpolation([[0, 0], [1, 1], [2, 4], [3, 9]])(3/2)", 2.2, 1e-14),
        ("interpolation([[0, 0], [1, 1], [2, 4], [3, 9]], {interpolation_order: 1})(3/2)", 2.5, 1e-15),
        ("interpolation([[0, 0], [1, 1], [2, 4], [3, 9]], {interpolation_order: 1})(2)", 4.0, 0.0),
    ]);
    check(&[
        ("find_minimum(|x| x, 1)", "error: the function has no least value on this side of the start: it goes on for ever"),
        ("linear_programming([1, 1], [[1, 2]], [3])", "[0, 3/2]"),
        ("linear_programming([-3, -5], [[1, 0], [0, 2], [3, 2]], [[4, -1], [12, -1], [18, -1]])", "[2, 6]"),
        // Equations, one of them twice.
        ("linear_programming([1, 2, 3], [[1, 1, 1], [2, 2, 2], [0, 1, 1]], [[4, 0], [8, 0], [1, 1]])", "[3, 1, 0]"),
        // Beale's program, on which the steepest choice goes round in circles.
        ("linear_programming([-3/4, 150, -1/50, 6], [[-1/4, 60, 1/25, -9], [-1/2, 90, 1/50, -3], [0, 0, -1, 0]], [0, 0, -1])", "[1/25, 0, 1, 0]"),
        ("linear_programming([1, 1], [[1, 0], [-1, 0]], [2, -1])", "linear_programming([1, 1], [[1, 0], [-1, 0]], [2, -1]) (no point satisfies every condition)"),
        ("linear_programming([-1, 0], [[0, 1]], [1])", "linear_programming([-1, 0], [[0, 1]], [1]) (the objective has no least value: it falls for ever)"),
    ]);
}

#[test]
fn graphs() {
    check(&[
        ("g = graph([rule(1, 2), rule(2, 3), rule(3, 1), rule(3, 4)])", "graph([1, 2, 3, 4], [directed_edge(1, 2), directed_edge(2, 3), directed_edge(3, 1), directed_edge(3, 4)])"),
        ("[adjacency_matrix(g), incidence_matrix(path_graph(3)), graph_laplacian(path_graph(3))]", "[[[0, 1, 0, 0], [0, 0, 1, 0], [1, 0, 0, 1], [0, 0, 0, 0]], [[1, 0], [1, 1], [0, 1]], [[1, -1, 0], [-1, 2, -1], [0, -1, 1]]]"),
        ("[find_shortest_path(g, 1, 4), find_shortest_path(g, 4, 1), graph_distance(g, 1, 4), graph_distance(g, 4, 1)]", "[[1, 2, 3, 4], [], 3, inf]"),
        ("w = graph([undirected_edge(a, b), undirected_edge(b, c), undirected_edge(a, c)], {edge_weight: [1/2, 1/3, 1]})\n[find_shortest_path(w, a, c), graph_distance(w, a, c)]", "[[a, b, c], 5/6]"),
        ("edge_list(find_spanning_tree(w))", "[undirected_edge(a, b), undirected_edge(b, c)]"),
        ("edge_count(find_spanning_tree(petersen_graph()))", "9"),
        ("[connected_components(g), weakly_connected_components([rule(3, 1), rule(2, 1), rule(5, 4)])]", "[[[1, 2, 3], [4]], [[3, 1, 2], [5, 4]]]"),
        ("topological_sort([rule(3, 1), rule(1, 2), rule(3, 2), rule(0, 3)])", "[0, 3, 1, 2]"),
        ("topological_sort(g)", "topological_sort(graph([1, 2, 3, 4], [directed_edge(1, 2), directed_edge(2, 3), directed_edge(3, 1), directed_edge(3, 4)])) (the graph goes in circles)"),
        ("[betweenness_centrality(path_graph(5)), betweenness_centrality(cycle_graph(4))]", "[[0, 3, 4, 3, 0], [0.5, 0.5, 0.5, 0.5]]"),
        ("[clustering_coefficient(complete_graph(4)), clustering_coefficient(g), clustering_coefficient(petersen_graph())]", "[1, 3/5, 0]"),
        ("[vertex_degree(petersen_graph()), max(graph_distance(petersen_graph(), 1))]", "[[3, 3, 3, 3, 3, 3, 3, 3, 3, 3], 2]"),
        (
            "table(|h| [vertex_count(h), edge_count(h)], [complete_graph(5), complete_graph([2, 3]), cycle_graph(5), star_graph(6), grid_graph([3, 4]), hypercube_graph(4), random_graph([10, 20]), barabasi_albert_graph(20, 2)])",
            "[[5, 10], [5, 6], [5, 5], [6, 5], [12, 17], [16, 32], [10, 20], [20, 37]]",
        ),
        ("[map(length, graph_embedding(g)), map(length, graph_embedding_3d(g)), graph_embedding(g) == graph_embedding(g)]", "[[2, 2, 2, 2], [3, 3, 3, 3], true]"),
    ]);
    near(&[
        ("total(page_rank_centrality([rule(1, 2), rule(2, 3), rule(3, 1), rule(3, 4)]))", 1.0, 1e-14),
        // Every vertex of a ring counts as much, and a star's middle (1 + 3 d)/(4 (1 + d)) of all.
        ("page_rank_centrality(cycle_graph(5))[2]", 0.2, 1e-15),
        ("page_rank_centrality(star_graph(4))[0]", (1.0 + 3.0 * 0.85) / (4.0 * 1.85), 1e-14),
        // The spectrum of Petersen's graph: 3, 1 five times, -2 four times.
        ("total(eigenvalues(n(adjacency_matrix(petersen_graph())))**2)", 30.0, 1e-12),
    ]);
    // No two vertices fall together, in the plane and in space, and the mean edge is 1.
    let edges = |pairs: &str| -> Vec<(usize, usize)> { pairs.split(' ').map(|p| p.split_once('-').map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap())).unwrap()).collect() };
    let petersen = edges("0-1 1-2 2-3 3-4 4-0 0-5 1-6 2-7 3-8 4-9 5-7 7-9 9-6 6-8 8-5");
    fn gap<const N: usize>(p: &[[f64; N]], i: usize, j: usize) -> f64 {
        p[i].iter().zip(&p[j]).map(|(a, b)| (a - b).powi(2)).sum::<f64>().sqrt()
    }
    fn is_open<const N: usize>(p: &[[f64; N]], edges: &[(usize, usize)]) {
        assert!((0..p.len()).all(|i| (0..i).all(|j| gap(p, i, j) > 0.3)), "{p:?}");
        assert!((edges.iter().map(|e| gap(p, e.0, e.1)).sum::<f64>() / edges.len() as f64 - 1.0).abs() < 1e-12);
    }
    is_open(&spring_layout_2d(10, &petersen), &petersen);
    is_open(&spring_layout_3d(10, &petersen), &petersen);
}

#[test]
fn the_earth() {
    near(&[
        ("geo_distance(\"Amsterdam\", \"Tokyo\")", 9311.1078, 1e-3),
        ("convert(geo_distance(\"Amsterdam\", \"Tokyo\"), \"miles\")", 5785.654, 1e-2),
        // The line from Flinders Peak to Buninyong, the published example for Vincenty's formulas.
        ("geo_distance([-37.95103342, 144.42486789], [-37.65282114, 143.92649553])/(1*u.m)", 54972.271, 1e-3),
        ("geo_direction([-37.95103342, 144.42486789], [-37.65282114, 143.92649553])/(1*u.deg)", 306.86815920333, 1e-6),
        ("geo_destination([-37.95103342, 144.42486789], [54972.271*u.m, 306.86815920333*u.deg])[0][1]", 143.92649553, 1e-8),
        // A quarter of the equator and of a meridian.
        ("geo_distance([0, 0], [0, 90])/(1*u.km)", 6378.137 * std::f64::consts::FRAC_PI_2, 1e-9),
        ("geo_distance([0, 0], [90, 0])/(1*u.km)", 10001.965729, 1e-6),
        ("geo_distance([0, 0], [0, 180])/(1*u.km)", 20015.1, 1.0),
        // The way to Tokyo goes far north.
        ("max(table(|p| p[0], geo_path([\"Amsterdam\", \"Tokyo\"])[0]))", 69.234, 1e-2),
    ]);
    check(&[
        ("[city_data(\"Zürich\", \"coordinates\"), city_data(\"amsterdam\", \"country\"), length(city_data()) >= 60]", "[[47.3769, 8.5417], \"Netherlands\", true]"),
        ("geo_position(\"Paris\")", "geo_position([48.8566, 2.3522])"),
        ("geo_position([91, 0])", "error: `[91, 0]` is no place on the Earth: the latitude is from -90 to 90"),
        // A path that has its places gets no more, and a map draws it.
        ("let p = geo_path([\"Amsterdam\", \"Tokyo\"])\n[geo_path(p[0]) == p, length(p[0])]", "[true, 43]"),
        ("geo_path([\"Amsterdam\", \"Tokyo\"])[0][0]", "[52.3676, 4.9041]"),
    ]);
}
