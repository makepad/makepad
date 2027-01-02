//! The names of functions and constants in Splash, for the heads terms use.
//!
//! A term's head is `BesselJ` and Splash writes `bessel_j`. The rule is mechanical (words apart by `_`, `3D` as `_3d`, a
//! test's `Q` as `is_`), and [`EXCEPTIONS`] lists the names that are shorter or that the rule would spell badly.

use crate::expr::value::is_constant;
use std::borrow::Cow;

/// Heads whose name in Splash is not their words.
const EXCEPTIONS: &[(&str, &str)] = &[
    ("D", "diff"),
    ("N", "n"),
    ("NDSolve", "ndsolve"),
    ("NSolve", "nsolve"),
    ("Log", "ln"),
    ("ArcSin", "asin"),
    ("ArcCos", "acos"),
    ("ArcTan", "atan"),
    ("CubeRoot", "cbrt"),
    ("Ceiling", "ceil"),
    ("Conjugate", "conj"),
    ("GCD", "gcd"),
    ("LCM", "lcm"),
    // `mod(...)` is the modules' root in Splash.
    ("Mod", "modulo"),
    // `if` is a word of the language.
    ("If", "when"),
    ("ExtendedGCD", "extended_gcd"),
    ("LUDecomposition", "lu_decomposition"),
    ("QRDecomposition", "qr_decomposition"),
    ("FourierDCT", "fourier_dct"),
    ("InverseFourierDCT", "inverse_fourier_dct"),
    ("Hypergeometric2F1", "hypergeometric_2f1"),
    ("StirlingS1", "stirling_s1"),
    ("StirlingS2", "stirling_s2"),
    ("RGBColor", "rgb"),
    ("GrayLevel", "gray"),
    ("Quantity", "qty"),
    ("UnitConvert", "convert"),
    ("Function", "function"),
];

/// Constants, as Splash and as terms name them.
pub const CONSTANTS: &[(&str, &str)] = &[
    ("Pi", "pi"),
    ("E", "e"),
    ("I", "i"),
    ("Infinity", "inf"),
    ("Indeterminate", "nan"),
    ("ComplexInfinity", "complex_inf"),
    ("Null", "nil"),
    ("GoldenRatio", "golden_ratio"),
    ("EulerGamma", "euler_gamma"),
];

/// Builtins a document may name its own values after: one letter is a variable first.
pub fn is_shadowable(name: &str) -> bool {
    name.chars().count() == 1
}

/// The Splash name of a head: `BesselJ` is `bessel_j`, `Plot3D` is `plot_3d`, `EvenQ` is `is_even`.
pub fn of_head(head: &str) -> Cow<'_, str> {
    if let Some(e) = EXCEPTIONS.iter().find(|e| e.0 == head) {
        return e.1.into();
    }
    // A letter alone is a function of the reader's.
    if head.len() < 2 || !head.starts_with(|c: char| c.is_ascii_uppercase()) {
        return head.into();
    }
    match head.strip_suffix('Q') {
        Some(test) if test.ends_with(|c: char| c.is_ascii_lowercase()) => format!("is_{}", words(test)).into(),
        _ => words(head).into(),
    }
}

fn words(name: &str) -> String {
    let c: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    for (i, &ch) in c.iter().enumerate() {
        let starts = i > 0
            && if ch.is_ascii_digit() {
                !c[i - 1].is_ascii_digit()
            } else {
                // `aB`, and the `S` of `NSum`.
                ch.is_ascii_uppercase() && (c[i - 1].is_ascii_lowercase() || c[i - 1].is_ascii_uppercase() && c.get(i + 1).is_some_and(char::is_ascii_lowercase))
            };
        if starts && !out.ends_with('_') {
            out.push('_');
        }
        out.push(ch.to_ascii_lowercase());
    }
    out
}

/// Symbols with a meaning of their own in pictures and options.
fn is_word(symbol: &str) -> bool {
    matches!(symbol, "Automatic" | "None" | "All" | "Axis" | "Bottom" | "Top" | "Full" | "Thick" | "Thin" | "Dashed" | "Dotted" | "DotDashed") || crate::graphics::Color::named(symbol).is_some()
}

/// The Splash name of a symbol. A reader's own `E` is kept apart from the constant as `$E`.
pub fn of_symbol(symbol: &str) -> Cow<'_, str> {
    match CONSTANTS.iter().find(|c| c.0 == symbol) {
        Some(c) => c.1.into(),
        None if is_word(symbol) => words(symbol).into(),
        None => symbol.strip_prefix('$').unwrap_or(symbol).into(),
    }
}

/// The symbol a reader's name stands for: never one of the constants.
pub fn symbol(name: &str) -> Cow<'_, str> {
    if is_constant(name) || is_word(name) { format!("${name}").into() } else { name.into() }
}

/// The constant a Splash name stands for.
pub fn constant(name: &str) -> Option<&'static str> {
    CONSTANTS.iter().find(|c| c.1 == name).map(|c| c.0)
}

/// `PlotRange` for `plot_range`: how terms name the options of a picture and the words those take.
pub fn camel(name: &str) -> String {
    name.split('_').map(|w| w.chars().take(1).flat_map(char::to_uppercase).chain(w.chars().skip(1)).collect::<String>()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_have_the_names_a_reader_expects() {
        for (head, name) in [
            ("Sin", "sin"), ("BesselJ", "bessel_j"), ("AiryAiPrime", "airy_ai_prime"), ("InverseCDF", "inverse_cdf"), ("PDF", "pdf"),
            ("NIntegrate", "n_integrate"), ("NSum", "n_sum"), ("Plot3D", "plot_3d"), ("ComplexPlot3D", "complex_plot_3d"),
            ("GraphEmbedding3D", "graph_embedding_3d"), ("EvenQ", "is_even"), ("KeyExistsQ", "is_key_exists"), ("Log", "ln"),
            ("RiemannSiegelZ", "riemann_siegel_z"), ("Factorial2", "factorial_2"), ("LogLogPlot", "log_log_plot"), ("f", "f"), ("F", "F"),
        ] {
            assert_eq!(of_head(head), name);
        }
        assert_eq!([of_symbol("Pi"), of_symbol("$E"), of_symbol("x"), of_symbol("LightGray")], ["pi", "E", "x", "light_gray"]);
        assert_eq!((symbol("E"), symbol("x")), ("$E".into(), "x".into()));
        assert_eq!(camel("view_point"), "ViewPoint");
    }
}
