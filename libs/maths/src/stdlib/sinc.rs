//! `sinc(x)`: `sin x / x`, and 1 at 0.

use super::Module;
use crate::error::Result;
use crate::expr::arith::{divide, minus, negate, power};
use crate::expr::numeric::{Field, NumericFn, F1};
use crate::expr::{Attributes, Env, Expr, Registry};
use crate::num::{Cx, Interval};

pub const MODULE: Module = Module {
    register,
    numeric: &[NumericFn { name: "Sinc", arity: 1, real: |x| sinc(x[0]), complex: Some(|z| complex(z[0])), interval: Some(|x| enclosure(x[0])) }],
    derivatives: &[("Sinc", derivative)],
    partials: &[],
};

fn register(r: &mut Registry) {
    r.with("Sinc", Attributes::LISTABLE.with(Attributes::NUMERIC_FUNCTION), "sinc(x): sin(x)/x, and 1 at 0", exact);
}

fn exact(env: &mut Env, args: &[Expr]) -> Result<Option<Expr>> {
    let [x] = args else { return Ok(None) };
    if let Expr::Real(x) = x {
        return Ok(Some(Expr::Real(sinc(*x))));
    }
    if x.is_zero() {
        return Ok(Some(Expr::one()));
    }
    // Where the sine has an exact value, so has the quotient. Its sign goes with that of x.
    let sine = env.apply(&Expr::sym("Sin"), vec![x.clone()])?;
    match (sine.args_of("Sin"), negate(sine.clone()).args_of("Sin")) {
        (Some(_), _) => Ok(None),
        (_, Some([y])) => Ok(Some(Expr::call("Sinc", [y.clone()]))),
        _ => divide(sine, x.clone()).map(Some),
    }
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 { 1.0 } else { x.sin() / x }
}

fn complex(z: Cx) -> Cx {
    if z == Cx::default() { Cx::real(1.0) } else { z.sin() / z }
}

fn enclosure(x: Interval) -> Option<Interval> {
    if x.contains(0.0) {
        // Between 1 - x^2/6 and 1, by the series.
        let rest = x.powi(2) * Interval::point(6.0).powi(-1);
        return (Interval::point(1.0) - rest).hull(Interval::point(1.0)).intersect(Interval::new(-1.0, 1.0)?);
    }
    Option::<Interval>::f1(F1::Sin, Some(x))?.div(x).ok()
}

/// `(cos x - sinc x) / x`
fn derivative(x: &Expr) -> Result<Expr> {
    let call = |f| Expr::call(f, [x.clone()]);
    crate::expr::arith::times([minus(call("Cos"), call("Sinc"))?, power(x.clone(), Expr::int(-1))?])
}
