//! The standard library: functions beyond the elementary ones, a module per field.
//!
//! A field adds a file here with a [`Module`] and lists it in [`MODULES`]. That is all it takes: its names are known to the
//! evaluator, its [`NumericFn`]s to `N`, plots, enclosures and numeric integration, and its derivatives to `D`.

mod automata;
mod combinatorics;
mod fft;
mod geo;
pub mod graph;
mod hypergraph;
mod linalg;
mod numtheory;
mod optimize;
mod riemann;
mod sinc;
mod special;
mod stats;

use crate::error::Result;
use crate::expr::numeric::NumericFn;
use crate::expr::{Expr, Registry};

/// The derivative of a function of one argument, at the argument given.
pub type Derivative = fn(&Expr) -> Result<Expr>;

/// The derivative of a function of several arguments with respect to one of them.
pub struct Partial {
    pub name: &'static str,
    pub arity: usize,
    /// Which argument, from 0.
    pub argument: usize,
    /// The derivative, given all arguments.
    pub slope: fn(&[Expr]) -> Result<Expr>,
}

/// What a field of functions brings.
pub struct Module {
    /// Adds the builtins, for exact values and rewriting.
    pub register: fn(&mut Registry),
    /// The functions of numbers, under the names of their builtins.
    pub numeric: &'static [NumericFn],
    /// Derivatives of functions of one argument by the function's name.
    pub derivatives: &'static [(&'static str, Derivative)],
    pub partials: &'static [Partial],
}

pub static MODULES: &[Module] = &[
    sinc::MODULE, special::MODULE, riemann::MODULE, numtheory::MODULE, combinatorics::MODULE, automata::MODULE, hypergraph::MODULE,
    linalg::MODULE, fft::MODULE, stats::MODULE, optimize::MODULE, graph::MODULE, geo::MODULE,
];

pub(crate) fn register(r: &mut Registry) {
    MODULES.iter().for_each(|m| (m.register)(r));
}

/// The numeric form of a library function with `arity` arguments.
pub fn numeric_fn(name: &str, arity: usize) -> Option<&'static NumericFn> {
    MODULES.iter().flat_map(|m| m.numeric).find(|f| f.name == name && f.arity == arity)
}

/// The derivative of a library function of one argument.
pub fn derivative(name: &str) -> Option<Derivative> {
    MODULES.iter().flat_map(|m| m.derivatives).find(|d| d.0 == name).map(|d| d.1)
}

/// The derivative of a library function of `arity` arguments with respect to argument `argument`, counted from 0.
pub fn partial(name: &str, arity: usize, argument: usize) -> Option<&'static Partial> {
    MODULES.iter().flat_map(|m| m.partials).find(|p| p.name == name && p.arity == arity && p.argument == argument)
}

#[cfg(test)]
mod tests {
    use crate::Runtime;

    #[test]
    fn a_module_reaches_every_part_of_the_system() {
        let mut env = Runtime::new();
        for (source, expected) in [("sinc(0)", "1"), ("sinc(pi)", "0"), ("sinc(q)", "sinc(q)"), ("sinc(-q)", "sinc(q)")] {
            assert_eq!(env.value_of(source).unwrap().to_string(), expected, "{source}");
        }
        let near = |env: &mut Runtime, source: &str, value: f64| {
            let got = env.value_of(source).unwrap();
            assert!(got.to_f64().is_some_and(|x| (x - value).abs() < 1e-9), "{source}: {got}");
        };
        near(&mut env, "n(sinc(2))", 2f64.sin() / 2.0);
        near(&mut env, "n(diff(sinc(x), x).eval({x: 2}))", 2f64.cos() / 2.0 - 2f64.sin() / 4.0);
        // Si(1), from its series.
        near(&mut env, "n_integrate(|x| sinc(x), 0..1)", 0.9460830703671831);
    }
}
