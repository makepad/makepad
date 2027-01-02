//! Computer algebra: exact polynomials, equivalent forms, calculus and equation solving.

pub mod calculus;
pub mod field;
pub mod integrate;
pub mod poly;
pub mod simplify;
pub mod solve;

pub use field::fraction_parts;

use crate::error::{MathsError, Result};
use crate::expr::value::is_constant;
use crate::expr::{Attributes, Condition, Env, Expr, Registry, SymId};
use calculus::Side;
use simplify::Assumptions;

/// `(e, conditions)` as a builtin's value: the conditions go to the evaluation's result.
fn conditional(env: &mut Env, (e, conditions): (Expr, Vec<Condition>)) -> Result<Option<Expr>> {
    conditions.into_iter().for_each(|c| env.require(c));
    Ok(Some(e))
}

/// Settles what a method did not find: the call stays as it is, with a note why.
pub(crate) fn or_unevaluated(env: &mut Env, r: Result<Expr>) -> Result<Option<Expr>> {
    match r {
        Ok(e) => Ok(Some(e)),
        Err(MathsError::NoAnswer(why)) => {
            env.note(why);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The variable of an expression that names none: its only symbol.
fn only_variable(e: &Expr) -> Result<Expr> {
    match e.variables()[..] {
        [x] => Ok(Expr::Sym(x)),
        _ => Err(MathsError::Argument("say which variable".into())),
    }
}

fn assumptions_of(args: &[Expr]) -> Assumptions {
    args.first().map_or_else(Assumptions::default, |a| match a.args_of("Rule") {
        Some([_, told]) => Assumptions::new(told),
        _ => Assumptions::new(a),
    })
}

/// Evaluates `args` with the variables of the specs free of values: `diff(x**2, x)` differentiates by x
/// where x is 3, too.
pub(crate) fn with_free<T>(env: &mut Env, variables: &[SymId], f: &mut dyn FnMut(&mut Env) -> Result<T>) -> Result<T> {
    match variables.split_first() {
        Some((x, rest)) => env.with_value(*x, None, |env| with_free(env, rest, f)),
        None => f(env),
    }
}

/// The variables that specs like `x`, `[x, 2]`, `[x, 0, 1]` or `rule(x, 0)` bind.
pub(crate) fn bound(specs: &[Expr]) -> Vec<SymId> {
    let name = |e: &Expr| match (e, e.as_call()) {
        (Expr::Sym(s), _) if !is_constant(s.name()) => vec![*s],
        (_, Some(("List", [first, ..]))) => match first {
            Expr::Sym(s) => vec![*s],
            _ => first.items().map_or_else(Vec::new, |i| i.iter().filter_map(Expr::as_sym).collect()),
        },
        (_, Some(("Rule", [Expr::Sym(s), _]))) => vec![*s],
        _ => Vec::new(),
    };
    specs.iter().flat_map(name).collect()
}

const HOLD: Attributes = Attributes::HOLD_ALL;

/// A held builtin whose first argument depends on the variables its later arguments bind.
pub(crate) type Held = fn(&mut Env, &Expr, &[Expr]) -> Result<Option<Expr>>;

pub(crate) fn held(env: &mut Env, args: &[Expr], f: Held) -> Result<Option<Expr>> {
    let Some((e, specs)) = args.split_first() else { return Ok(None) };
    with_free(env, &bound(specs), &mut |env| {
        let e = env.evaluate(e)?;
        let specs = specs.iter().map(|s| env.evaluate(s)).collect::<Result<Vec<_>>>()?;
        f(env, &e, &specs)
    })
}

/// A call left as it is, but with evaluated arguments.
fn stays(name: &str, e: &Expr, specs: &[Expr]) -> Expr {
    Expr::call(name, std::iter::once(e.clone()).chain(specs.iter().cloned()).collect::<Vec<_>>())
}

pub fn register(r: &mut Registry) {
    forms(r);
    analysis(r);
    integrals(r);
    equations(r);
}

fn forms(r: &mut Registry) {
    let list = Attributes::LISTABLE;
    r.with("Expand", list, "expand(e): products and powers of sums multiplied out", |env, args| {
        let [e, ..] = args else { return Ok(None) };
        simplify::expand(env, e).map(Some)
    });
    macro_rules! form {
        ($name:literal, $help:literal, $f:path) => {
            r.with($name, list, $help, |env, args| {
                let [e, ..] = args else { return Ok(None) };
                let found = $f(env, e)?;
                conditional(env, found)
            });
        };
    }
    form!("Factor", "factor(e): the irreducible factors over the rationals", simplify::factor);
    form!("Together", "together(e): one fraction in lowest terms", simplify::together);
    form!("Cancel", "cancel(e): common factors of numerator and denominator removed, with the condition that they are not 0", simplify::cancel);
    r.function("Collect", "collect(e, x): the powers of x, each once", |env, args| {
        let [e, x] = args else { return Ok(None) };
        simplify::collect(env, e, x).map(Some)
    });
    r.function("Coefficient", "coefficient(e, x, n): what multiplies x**n", |env, args| {
        let (e, x, n) = match args {
            [e, x] => (e, x, 1),
            [e, x, n] => (e, x, n.as_i64().unwrap_or(-1)),
            _ => return Ok(None),
        };
        let c = simplify::polynomial_in(env, e, x)?;
        Ok(c.map(|c| usize::try_from(n).ok().and_then(|n| c.get(n).cloned()).unwrap_or_else(Expr::zero)))
    });
    r.function("CoefficientList", "coefficient_list(p, x): from the constant up", |env, args| {
        let [e, x] = args else { return Ok(None) };
        Ok(simplify::polynomial_in(env, e, x)?.map(Expr::list))
    });
    r.function("Apart", "apart(e, x): partial fractions", |env, args| {
        let (e, x) = match args {
            [e] => (e, only_variable(e)?),
            [e, x] => (e, x.clone()),
            _ => return Ok(None),
        };
        simplify::apart(env, e, &x).map(Some)
    });
    r.function("Simplify", "simplify(e), or simplify(e, assumptions): the shortest form found", |env, args| {
        let [e, told @ ..] = args else { return Ok(None) };
        let found = simplify::simplify(env, e, &assumptions_of(told), false)?;
        conditional(env, found)
    });
    r.function("FullSimplify", "full_simplify(e), or with assumptions: like `simplify`, trying more", |env, args| {
        let [e, told @ ..] = args else { return Ok(None) };
        let found = simplify::simplify(env, e, &assumptions_of(told), true)?;
        conditional(env, found)
    });
    r.with("TrigExpand", list, "trig_expand(e): functions of sums of angles opened", |env, args| args.first().map(|e| simplify::trig_expand(env, e)).transpose());
    r.with("TrigReduce", list, "trig_reduce(e): products of sines and cosines as sums", |env, args| args.first().map(|e| simplify::trig_reduce(env, e)).transpose());
    r.with("TrigSimplify", list, "trig_simplify(e): `simplify` with all trigonometric identities", |env, args| {
        let [e] = args else { return Ok(None) };
        let found = simplify::simplify(env, e, &Assumptions::default(), true)?;
        conditional(env, found)
    });
    r.with("PowerExpand", list, "power_expand(e): roots and logarithms of products split, for positive factors", |env, args| {
        let [e] = args else { return Ok(None) };
        let new = simplify::power_expand(env, e)?;
        if new != *e {
            env.require(Condition::Note("the bases are positive".into()));
        }
        Ok(Some(new))
    });
    r.with("ComplexExpand", list, "complex_expand(e): real and imaginary part for real variables", |_, args| {
        let [e] = args else { return Ok(None) };
        let Some((re, im)) = simplify::rectangular(e) else { return Ok(None) };
        crate::expr::arith::plus([re, crate::expr::arith::times([Expr::sym("I"), im])?]).map(Some)
    });
    r.function("VerifyEqual", "verify_equal(a, b, assumptions): whether a and b are equal where both are defined", |env, args| {
        let [a, b, told @ ..] = args else { return Ok(None) };
        let verdict = simplify::verify_equal(env, a, b, &assumptions_of(told))?;
        report(env, &verdict)
    });
    r.function("CheckClaim", "check_claim(a == b, assumptions): whether a statement holds everywhere", |env, args| {
        let [claim, told @ ..] = args else { return Ok(None) };
        let verdict = match claim {
            Expr::Bool(holds) => simplify::Verdict::settled(*holds),
            _ => simplify::check_claim(env, claim, &assumptions_of(told))?,
        };
        report(env, &verdict)
    });
}

fn report(env: &mut Env, verdict: &simplify::Verdict) -> Result<Option<Expr>> {
    env.set_evidence(verdict.evidence);
    verdict.conditions.iter().for_each(|c| env.require(c.clone()));
    Ok(Some(verdict.to_expr()))
}

fn analysis(r: &mut Registry) {
    r.with("D", HOLD, "diff(e, x), diff(e, x, n), diff(e, x, y): the derivative", |env, args| {
        held(env, args, |env, e, specs| {
            let mut out = e.clone();
            for s in specs {
                out = calculus::derivatives(env, &out, s)?;
            }
            Ok(Some(out))
        })
    });
    macro_rules! vector {
        ($name:literal, $help:literal, $f:path) => {
            r.with($name, HOLD, $help, |env, args| held(env, args, |env, e, specs| {
                let [x] = specs else { return Ok(None) };
                $f(env, e, x).map(Some)
            }));
        };
    }
    vector!("Grad", "grad(f, [x, y, z]): the gradient", calculus::gradient);
    vector!("Div", "div([fx, fy, fz], [x, y, z]): the divergence", calculus::divergence);
    vector!("Curl", "curl([fx, fy, fz], [x, y, z]): the curl", calculus::curl);
    vector!("Laplacian", "laplacian(f, [x, y, z])", calculus::laplacian);
    vector!("Jacobian", "jacobian([f, g], [x, y]): the derivatives of each function by each variable", calculus::jacobian);
    vector!("Hessian", "hessian(f, [x, y]): the second derivatives", calculus::hessian);
    r.with("Series", HOLD, "series(|x| f, a, n): the power series at a up to order n", |env, args| {
        held(env, args, |env, e, specs| {
            let [spec] = specs else { return Ok(None) };
            let Some([Expr::Sym(x), a, n]) = spec.args_of("List") else { return Ok(None) };
            let Some(n) = n.as_i64() else { return Ok(None) };
            let found = calculus::series(env, e, *x, a, n);
            Ok(or_unevaluated(env, found)?.or_else(|| Some(stays("Series", e, specs))))
        })
    });
    r.with("Limit", HOLD, "limit(|x| f, a), with a third argument \"from_above\" or \"from_below\"", |env, args| {
        held(env, args, |env, e, specs| {
            let (target, side) = match specs {
                [t] => (t, Side::Both),
                [t, direction] => {
                    let told = direction.args_of("Rule").map_or(direction, |r| &r[1]);
                    match told {
                        Expr::Str(s) if &**s == "from_above" => (t, Side::Above),
                        Expr::Str(s) if &**s == "from_below" => (t, Side::Below),
                        _ => return Ok(None),
                    }
                }
                _ => return Ok(None),
            };
            let Some([Expr::Sym(x), a]) = target.args_of("Rule") else { return Ok(None) };
            let found = calculus::limit(env, e, *x, a, side);
            Ok(or_unevaluated(env, found)?.or_else(|| Some(stays("Limit", e, specs))))
        })
    });
    r.with("Sum", HOLD, "sum(|i| f, a..=b): exact, in closed form for symbolic bounds", |env, args| {
        let found = calculus::sum_or_product(env, args, true);
        match found {
            Err(MathsError::NoAnswer(why)) => {
                env.note(why);
                Ok(None)
            }
            other => other,
        }
    });
    r.with("Product", HOLD, "product(|i| f, a..=b): exact, in closed form for symbolic bounds", |env, args| calculus::sum_or_product(env, args, false));
    r.with("NSum", HOLD, "n_sum(|i| f, a..=b): the sum as a number", |env, args| {
        held(env, args, |env, e, specs| {
            let [spec] = specs else { return Ok(None) };
            let Some([Expr::Sym(i), a, b]) = spec.args_of("List") else { return Ok(None) };
            let Some(from) = a.as_i64() else { return Ok(None) };
            if b.is_sym("Infinity") {
                let found = calculus::numeric_sum(env, e, *i, from).map(Expr::Real);
                return or_unevaluated(env, found);
            }
            let Some(to) = b.as_i64() else { return Ok(None) };
            let program = crate::expr::numeric::NumProg::compile(&[e.clone()], &[*i])?;
            let (mut sum, mut lost) = (0.0f64, 0.0f64);
            for k in from..=to {
                env.charge(program.ops.len() as u64)?;
                // Neumaier: what each addition rounds off is added at the end.
                let y = program.eval(&[k as f64]);
                let next = sum + y;
                lost += if sum.abs() >= y.abs() { (sum - next) + y } else { (y - next) + sum };
                sum = next;
            }
            Ok(Some(Expr::Real(sum + lost)))
        })
    });
}

/// A range `[x, a, b]` with numeric ends.
pub(crate) fn numeric_range(spec: &Expr) -> Result<(SymId, f64, f64)> {
    match spec.args_of("List") {
        Some([Expr::Sym(x), a, b]) => Ok((*x, calculus::real_bound(a)?, calculus::real_bound(b)?)),
        _ => Err(MathsError::Argument(format!("`{spec}` is not a range: write `from..to`"))),
    }
}

fn integrals(r: &mut Registry) {
    r.with("Integrate", HOLD, "integrate(f, x), integrate(|x| f, a..b)", |env, args| {
        held(env, args, |env, e, specs| {
            let mut out = e.clone();
            // The last range is the innermost.
            for s in specs.iter().rev() {
                let found = match s.args_of("List") {
                    Some([Expr::Sym(x), a, b]) => integrate::definite(env, &out, *x, a, b),
                    _ => match s {
                        Expr::Sym(x) => integrate::indefinite(env, &out, *x),
                        _ => return Err(MathsError::Argument(format!("{s} is not a variable to integrate over"))),
                    },
                };
                match or_unevaluated(env, found)? {
                    Some(v) => out = v,
                    None => return Ok(Some(stays("Integrate", e, specs))),
                }
            }
            Ok(Some(out))
        })
    });
    r.with("NIntegrate", HOLD, "n_integrate(|x, y| f, a..b, c..d): the integral as a number; the values of f may be complex", |env, args| {
        held(env, args, |env, e, specs| {
            let ranges = specs.iter().map(numeric_range).collect::<Result<Vec<_>>>()?;
            let found = integrate::quadrature(env, e, &ranges, 1e-10).map(Expr::complex);
            Ok(or_unevaluated(env, found)?.or_else(|| Some(stays("NIntegrate", e, specs))))
        })
    });
}

fn list_of(e: &Expr) -> Vec<Expr> {
    match (e.items(), e.args_of("And")) {
        (Some(items), _) => items.into_owned(),
        (_, Some(all)) => all.to_vec(),
        _ => vec![e.clone()],
    }
}

/// The equations and unknowns of `solve(eqs, x)`, with the unknowns free of values.
fn system(env: &mut Env, args: &[Expr]) -> Result<(Vec<Expr>, Vec<SymId>)> {
    let named = |e: &Expr| list_of(e).iter().map(|x| x.as_sym().ok_or_else(|| MathsError::Argument(format!("{x} is not an unknown")))).collect::<Result<Vec<_>>>();
    let unknowns = match args {
        [_] => None,
        [_, x, ..] => Some(named(x)?),
        [] => return Err(MathsError::Argument("there is no equation".into())),
    };
    let e = with_free(env, unknowns.as_deref().unwrap_or(&[]), &mut |env| env.evaluate(&args[0]))?;
    let unknowns = unknowns.unwrap_or_else(|| e.variables());
    Ok((list_of(&e), unknowns))
}

/// `True` and `False` among the equations: nothing to solve, or no solution.
fn settled(equations: &mut Vec<Expr>) -> bool {
    equations.retain(|e| *e != Expr::Bool(true));
    equations.contains(&Expr::Bool(false))
}

fn equations(r: &mut Registry) {
    r.with("Solve", HOLD, "solve(|x| equation), solve(|x, y| [eq1, eq2]), solve(equation, x): the exact solutions", |env, args| {
        let (mut eqs, x) = system(env, args)?;
        if settled(&mut eqs) {
            return Ok(Some(Expr::list([])));
        }
        let found = solve::solve(env, &eqs, &x).map(|s| Expr::list(s.into_iter().map(solution_rules).collect::<Vec<_>>()));
        or_unevaluated(env, found)
    });
    r.with("NSolve", HOLD, "nsolve(|x| equation): the solutions as numbers", |env, args| {
        let (mut eqs, x) = system(env, args)?;
        if settled(&mut eqs) {
            return Ok(Some(Expr::list([])));
        }
        let found = match (&eqs[..], &x[..]) {
            ([f], [x]) => {
                let f = solve::residual(f)?;
                solve::numeric_roots(env, &f, *x).map(|z| Expr::list(z.into_iter().map(|z| solution_rules(vec![(*x, Expr::complex(z))])).collect::<Vec<_>>()))
            }
            _ => solve::solve(env, &eqs, &x).and_then(|s| crate::expr::functions::numericize(env, &Expr::list(s.into_iter().map(solution_rules).collect::<Vec<_>>()))),
        };
        or_unevaluated(env, found)
    });
    r.with("FindRoot", HOLD, "find_root(|x| f, start), find_root(|x| f, lo..hi), find_root(|x, y| [f, g], [a, b])", |env, args| {
        let [f, spec] = args else { return Ok(None) };
        let specs = match spec.args_of("List") {
            Some(all) if all.iter().all(Expr::is_list) => all.to_vec(),
            _ => vec![spec.clone()],
        };
        let names = bound(&specs);
        let e = with_free(env, &names, &mut |env| env.evaluate(f))?;
        let system = list_of(&e).iter().map(solve::residual).collect::<Result<Vec<_>>>()?;
        let mut starts = Vec::new();
        for s in &specs {
            let bounds = s.args_of("List").map_or(&[][..], |a| &a[1..]).iter().map(|b| calculus::real_bound(&env.evaluate(b)?)).collect::<Result<Vec<_>>>()?;
            starts.push(bounds);
        }
        let found = match (&system[..], &starts[..]) {
            ([f], [ends]) if ends.len() == 2 => {
                let program = crate::expr::numeric::NumProg::compile(&[f.clone()], &names)?;
                solve::brent(&mut |x| program.eval(&[x]), ends[0], ends[1]).map(|x| vec![x])
            }
            _ => {
                let start = starts.iter().map(|s| s.first().copied().unwrap_or(0.0)).collect::<Vec<_>>();
                solve::newton(env, &system, &names, &start)
            }
        };
        let found = found.map(|x| solution_rules(names.iter().copied().zip(x.into_iter().map(Expr::Real)).collect()));
        or_unevaluated(env, found)
    });
    r.with("NDSolve", HOLD, "ndsolve(|t, x| slope, x0, 0..10): the solution of x' = slope from x0, a function of t; with lists for several unknowns", |env, args| {
        let [eqs, functions, range, options @ ..] = args else { return Ok(None) };
        // A function may be named x or x[t].
        let functions: Vec<SymId> = list_of(functions).iter().filter_map(|f| f.as_sym().or_else(|| if let Expr::Call(h, _) = f { h.as_sym() } else { None })).collect();
        let mut free = functions.clone();
        free.extend(bound(std::slice::from_ref(range)));
        let (eqs, range) = with_free(env, &free, &mut |env| Ok((env.evaluate(eqs)?, env.evaluate(range)?)))?;
        let (t, a, b) = numeric_range(&range)?;
        let stiff = options.iter().any(|o| matches!(o.args_of("Rule"), Some([_, Expr::Str(m)]) if m.starts_with("Stiff")));
        let method = if stiff { solve::Method::Stiff } else { solve::Method::Automatic };
        let found = solve::solve_ode(env, &list_of(&eqs), &functions, t, (a, b), 1e-9, method);
        or_unevaluated(env, found)
    });
    r.operator("InterpolatingFunction", Attributes::NONE, "interpolating_function(...)(t): a tabulated function at t", |_, params, args| {
        let [t] = args else { return Ok(None) };
        if let Some(ts) = t.to_f64s().filter(|_| t.is_list()) {
            return Ok(ts.iter().map(|t| solve::interpolate(params, *t)).collect::<Option<Vec<_>>>().map(Expr::vector));
        }
        Ok(crate::expr::numeric::to_real(t).and_then(|t| solve::interpolate(params, t)).map(Expr::Real))
    });
}

fn solution_rules(s: solve::Solution) -> Expr {
    Expr::list(s.into_iter().map(|(x, v)| Expr::rule(Expr::Sym(x), v)).collect::<Vec<_>>())
}
