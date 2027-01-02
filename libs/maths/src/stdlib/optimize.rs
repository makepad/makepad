//! Least and greatest values, fits to data, interpolation and linear programs.

use super::fft::{number, split_options, unknown_option};
use super::linalg::{least_squares, svd, work, Data, Mat, Tensor};
use super::stats::Random;
use super::Module;
use crate::cas::solve::brent;
use crate::cas::{bound, or_unevaluated, with_free};
use crate::error::{MathsError, Result};
use crate::expr::arith::{plus, times};
use crate::expr::functions::bad;
use crate::expr::numeric::{to_real, Dual, NumProg};
use crate::expr::{Attributes, Env, Expr, Registry, SymId};
use crate::num::BigRat;

type Outcome = Result<Option<Expr>>;

pub const MODULE: Module = Module { register, numeric: &[], derivatives: &[], partials: &[] };

fn no_answer<T>(message: &str) -> Result<T> {
    Err(MathsError::NoAnswer(message.into()))
}

// Least values

/// A function to make small. What is no number counts as infinitely large.
struct Objective {
    program: NumProg,
    /// -1 to look for the greatest value.
    sign: f64,
}

impl Objective {
    fn at(&self, x: &[f64]) -> f64 {
        let y = self.sign * self.program.eval(x);
        if y.is_nan() { f64::INFINITY } else { y }
    }

    fn slope(&self, x: &[f64], i: usize) -> f64 {
        self.sign * self.program.derivative(x, i).slope
    }

    fn gradient(&self, x: &[f64]) -> Vec<f64> {
        (0..x.len()).map(|i| self.slope(x, i)).collect()
    }

    /// The cost of `times` evaluations.
    fn charge(&self, env: &mut Env, times: usize) -> Result<()> {
        work(env, self.program.ops.len() * times)
    }
}

const GOLD: f64 = 1.618033988749895;

/// Brent's method for the least value between `a` and `c`, with `b` between them and no higher than either.
fn least_between(f: &dyn Fn(f64) -> f64, a: f64, b: f64, c: f64) -> f64 {
    let (mut lo, mut hi) = (a.min(c), a.max(c));
    let (mut x, mut w, mut v) = (b, b, b);
    let mut fx = f(x);
    let (mut fw, mut fv) = (fx, fx);
    let (mut step, mut before) = (0.0f64, 0.0f64);
    for _ in 0..200 {
        let mid = 0.5 * (lo + hi);
        let tolerance = 1e-9 * x.abs() + 1e-12;
        if (x - mid).abs() <= 2.0 * tolerance - 0.5 * (hi - lo) {
            break;
        }
        // The lowest point of the parabola through the three best points, or a golden section of the longer side.
        let r = (x - w) * (fx - fv);
        let q = (x - v) * (fx - fw);
        let (mut p, mut q) = ((x - v) * q - (x - w) * r, 2.0 * (q - r));
        if q > 0.0 { p = -p } else { q = -q }
        if before.abs() > tolerance && p.abs() < (0.5 * q * before).abs() && p > q * (lo - x) && p < q * (hi - x) {
            before = step;
            step = p / q;
            if x + step - lo < 2.0 * tolerance || hi - x - step < 2.0 * tolerance {
                step = tolerance.copysign(mid - x);
            }
        } else {
            before = if x < mid { hi - x } else { lo - x };
            step = (2.0 - GOLD) * before;
        }
        let u = x + if step.abs() >= tolerance { step } else { tolerance.copysign(step) };
        let fu = f(u);
        if fu <= fx {
            if u < x { hi = x } else { lo = x }
            (v, fv, w, fw, x, fx) = (w, fw, x, fx, u, fu);
        } else {
            if u < x { lo = u } else { hi = u }
            if fu <= fw || w == x {
                (v, fv, w, fw) = (w, fw, u, fu);
            } else if fu <= fv || v == x || v == w {
                (v, fv) = (u, fu);
            }
        }
    }
    x
}

/// Values fix the lowest point of a smooth function to half the digits only; the root of its slope has the rest.
fn polish(f: &Objective, x: f64, lo: f64, hi: f64) -> f64 {
    let reach = 1e-5 * (1.0 + x.abs());
    let (a, b) = ((x - reach).max(lo), (x + reach).min(hi));
    if !(f.slope(&[a], 0) < 0.0 && f.slope(&[b], 0) > 0.0) {
        return x;
    }
    match brent(&mut |x| f.slope(&[x], 0), a, b) {
        Ok(better) if f.at(&[better]) <= f.at(&[x]) + 1e-14 * (1.0 + f.at(&[x]).abs()) => better,
        _ => x,
    }
}

/// Downhill from `start` until the function rises again, then to the bottom.
fn least_from(f: &Objective, start: f64, env: &mut Env) -> Result<f64> {
    let g = |x: f64| f.at(&[x]);
    let (mut a, mut b) = (start, start + 0.1 * (1.0 + start.abs()));
    let (fa, mut fb) = (g(a), g(b));
    if fa.is_infinite() && fb.is_infinite() {
        return no_answer("the function has no value at the start");
    }
    if fb > fa {
        (a, b, fb) = (b, a, fa);
    }
    let mut c = b + GOLD * (b - a);
    let mut fc = g(c);
    while fc < fb {
        f.charge(env, 1)?;
        if c.abs() > 1e100 || fc == f64::NEG_INFINITY {
            return no_answer("the function has no least value on this side of the start: it goes on for ever");
        }
        (a, b, fb) = (b, c, fc);
        c = b + GOLD * (b - a);
        fc = g(c);
    }
    f.charge(env, 300)?;
    Ok(polish(f, least_between(&g, a, b, c), f64::NEG_INFINITY, f64::INFINITY))
}

/// The least value from `lo` to `hi`: the lowest of evenly spread points leads to it.
fn least_in(f: &Objective, lo: f64, hi: f64, env: &mut Env) -> Result<f64> {
    const POINTS: usize = 128;
    f.charge(env, POINTS + 300)?;
    let at = |i: usize| if i == POINTS { hi } else { lo + (hi - lo) * i as f64 / POINTS as f64 };
    let best = (0..=POINTS).min_by(|&i, &j| f.at(&[at(i)]).total_cmp(&f.at(&[at(j)]))).unwrap_or(0);
    if f.at(&[at(best)]) == f64::INFINITY {
        return no_answer("the function has no value in this range");
    }
    let x = least_between(&|x| f.at(&[x]), at(best.saturating_sub(1)), at(best), at((best + 1).min(POINTS)));
    let x = polish(f, x, lo, hi);
    // An end may be the lowest point.
    Ok([lo, hi].into_iter().fold(x, |x, end| if f.at(&[end]) <= f.at(&[x]) { end } else { x }))
}

fn inner(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// The method of Broyden, Fletcher, Goldfarb and Shanno: steps by a growing picture of the inverse second derivatives.
fn quasi_newton(f: &Objective, start: Vec<f64>, env: &mut Env) -> Result<Vec<f64>> {
    let n = start.len();
    let mut x = start;
    let (mut y, mut g) = (f.at(&x), f.gradient(&x));
    let mut h: Mat<f64> = Mat::identity(n);
    let mut fresh = true;
    for _ in 0..200 * (n + 5) {
        work(env, 8 * n * n)?;
        if !g.iter().all(|g| g.is_finite()) || g.iter().all(|g| *g == 0.0) {
            break;
        }
        let mut d: Vec<f64> = (0..n).map(|i| -inner(h.row(i), &g)).collect();
        let mut slope = inner(&d, &g);
        if slope >= 0.0 {
            (h, fresh) = (Mat::identity(n), true);
            d = g.iter().map(|g| -g).collect();
            slope = inner(&d, &g);
        }
        // Between a step that falls too little and one whose slope is still steep.
        let mut t = if fresh { 1.0f64.min(1.0 / inner(&g, &g).sqrt()) } else { 1.0 };
        let (mut lo, mut hi) = (0.0, f64::INFINITY);
        let mut next = None;
        for _ in 0..80 {
            f.charge(env, n + 2)?;
            let to: Vec<f64> = x.iter().zip(&d).map(|(x, d)| x + t * d).collect();
            let value = f.at(&to);
            if value == f64::NEG_INFINITY || to.iter().any(|x| x.abs() > 1e100) {
                return no_answer("the function has no least value: it goes on for ever");
            }
            if value > y + 1e-4 * t * slope || value == f64::INFINITY {
                hi = t;
            } else {
                let gradient = f.gradient(&to);
                let steep = inner(&d, &gradient) < 0.9 * slope;
                next = Some((to, value, gradient));
                if !steep {
                    break;
                }
                lo = t;
            }
            t = if hi.is_finite() { 0.5 * (lo + hi) } else { 2.0 * t };
        }
        let Some((to, value, gradient)) = next else {
            if fresh {
                break;
            }
            (h, fresh) = (Mat::identity(n), true);
            continue;
        };
        let s: Vec<f64> = to.iter().zip(&x).map(|(a, b)| a - b).collect();
        let u: Vec<f64> = gradient.iter().zip(&g).map(|(a, b)| a - b).collect();
        let still = s.iter().zip(&to).all(|(s, x)| s.abs() <= f64::EPSILON * x.abs());
        (x, y, g) = (to, value, gradient);
        if still {
            break;
        }
        let along = inner(&s, &u);
        if along > 0.0 {
            if fresh {
                let k = along / inner(&u, &u);
                h = Mat::filled(n, n, |i, j| if i == j { k } else { 0.0 });
                fresh = false;
            }
            let hu: Vec<f64> = (0..n).map(|i| inner(h.row(i), &u)).collect();
            let k = (1.0 + inner(&u, &hu) / along) / along;
            h = Mat::filled(n, n, |i, j| h.at(i, j) + k * s[i] * s[j] - (hu[i] * s[j] + s[i] * hu[j]) / along);
        }
    }
    Ok(x)
}

/// Nelder and Mead's simplex, which needs no derivatives.
fn simplex_search(f: &Objective, start: &[f64], size: f64, env: &mut Env) -> Result<Vec<f64>> {
    let n = start.len();
    let mut corners: Vec<(f64, Vec<f64>)> = (0..=n)
        .map(|i| {
            let mut x = start.to_vec();
            if i > 0 {
                x[i - 1] += size * (1.0 + x[i - 1].abs());
            }
            (f.at(&x), x)
        })
        .collect();
    for _ in 0..500 * (n + 1) {
        f.charge(env, n + 2)?;
        corners.sort_by(|a, b| a.0.total_cmp(&b.0));
        let wide = (0..n).any(|i| corners.iter().any(|c| (c.1[i] - corners[0].1[i]).abs() > 1e-13 * (1.0 + corners[0].1[i].abs())));
        if !wide || corners[0].0 == f64::NEG_INFINITY {
            break;
        }
        let centre: Vec<f64> = (0..n).map(|i| corners[..n].iter().map(|c| c.1[i]).sum::<f64>() / n as f64).collect();
        let worst = corners[n].clone();
        let along = |t: f64| {
            let x: Vec<f64> = centre.iter().zip(&worst.1).map(|(c, w)| c + t * (c - w)).collect();
            (f.at(&x), x)
        };
        let mirrored = along(1.0);
        let better = if mirrored.0 < corners[0].0 {
            let far = along(2.0);
            Some(if far.0 < mirrored.0 { far } else { mirrored })
        } else if mirrored.0 < corners[n - 1].0 {
            Some(mirrored)
        } else {
            let near = along(if mirrored.0 < worst.0 { 0.5 } else { -0.5 });
            (near.0 < worst.0.min(mirrored.0)).then_some(near)
        };
        match better {
            Some(corner) => corners[n] = corner,
            None => {
                let best = corners[0].1.clone();
                for c in &mut corners[1..] {
                    c.1.iter_mut().zip(&best).for_each(|(x, b)| *x = 0.5 * (*x + b));
                    c.0 = f.at(&c.1);
                }
            }
        }
    }
    corners.sort_by(|a, b| a.0.total_cmp(&b.0));
    if corners[0].0 == f64::NEG_INFINITY { no_answer("the function has no least value: it goes on for ever") } else { Ok(corners.swap_remove(0).1) }
}

/// Slopes first; a simplex goes on where they end on a crease or a pass.
fn least_near(f: &Objective, start: Vec<f64>, env: &mut Env) -> Result<Vec<f64>> {
    if f.at(&start) == f64::INFINITY {
        return no_answer("the function has no value at the start");
    }
    let mut x = quasi_newton(f, start, env)?;
    for _ in 0..8 {
        let (y, g) = (f.at(&x), f.gradient(&x));
        let settled = g.iter().zip(&x).all(|(g, x)| (g * (1.0 + x.abs())).abs() <= 1e-6 * (1.0 + y.abs()));
        let pass = || (0..x.len()).any(|i| [-1e-3, 1e-3].iter().any(|d| {
            let mut near = x.clone();
            near[i] += d * (1.0 + near[i].abs());
            f.at(&near) < y - 1e-12 * (1.0 + y.abs())
        }));
        if settled && !pass() {
            break;
        }
        let found = simplex_search(f, &x, 0.05, env)?;
        let found = quasi_newton(f, found, env)?;
        if f.at(&found) >= y - 1e-14 * (1.0 + y.abs()) {
            break;
        }
        x = found;
    }
    Ok(x)
}

/// A variable with its start and its range.
struct Search {
    start: Option<f64>,
    range: Option<(f64, f64)>,
}

fn optimum(args: &[Expr], sign: f64, env: &mut Env) -> Outcome {
    let [f, specs @ ..] = args else { return Ok(None) };
    // {x, 1} is one variable, {{x, 1}, {y, 2}} and {x, y} are two.
    let several = |s: &Expr| s.args_of("List").is_some_and(|i| !i.is_empty() && (i.iter().all(Expr::is_list) || i.len() > 1 && i.iter().all(|x| x.as_sym().is_some_and(|x| !env.is_defined(x) && !crate::expr::value::is_constant(x.name())))));
    let specs: Vec<Expr> = match specs {
        [] => return Ok(None),
        [all] if several(all) => all.args_of("List").unwrap_or(&[]).to_vec(),
        all => all.to_vec(),
    };
    let names = bound(&specs);
    if names.len() != specs.len() {
        return bad("write {x, start} or {x, from, to} for each variable");
    }
    let f = with_free(env, &names, &mut |env| env.evaluate(f))?;
    let mut searches = Vec::new();
    for s in &specs {
        let numbers = s.args_of("List").map_or(&[][..], |a| &a[1..]).iter().map(|b| number(&env.evaluate(b)?)).collect::<Result<Vec<_>>>()?;
        searches.push(match numbers[..] {
            [] => Search { start: None, range: None },
            [start] => Search { start: Some(start), range: None },
            [a, b] if a < b => Search { start: None, range: Some((a, b)) },
            [start, a, b] if a <= start && start <= b && a < b => Search { start: Some(start), range: Some((a, b)) },
            _ => return bad("write {x, start}, {x, from, to} or {x, start, from, to}"),
        });
    }
    let objective = Objective { program: NumProg::compile(&[f], &names)?, sign };
    let found = least(&objective, &searches, env).map(|x| {
        let rules = names.iter().zip(&x).map(|(n, x)| Expr::rule(Expr::Sym(*n), Expr::Real(*x + 0.0))).collect::<Vec<_>>();
        Expr::list([Expr::Real(objective.program.eval(&x) + 0.0), Expr::list(rules)])
    });
    or_unevaluated(env, found)
}

fn least(f: &Objective, searches: &[Search], env: &mut Env) -> Result<Vec<f64>> {
    if let [s] = searches {
        return Ok(vec![match s.range {
            Some((a, b)) => least_in(f, a, b, env)?,
            None => least_from(f, s.start.unwrap_or(1.0), env)?,
        }]);
    }
    if searches.iter().all(|s| s.range.is_none()) {
        return least_near(f, searches.iter().map(|s| s.start.unwrap_or(1.0)).collect(), env);
    }
    // Ranges: the best of some spread points, then downhill with steps that stop at the ends.
    let clamp = |x: Vec<f64>| -> Vec<f64> { x.into_iter().zip(searches).map(|(x, s)| s.range.map_or(x, |(a, b)| x.clamp(a, b))).collect() };
    let mut random = Random::new(0);
    let mut starts: Vec<Vec<f64>> = vec![clamp(searches.iter().map(|s| s.start.or(s.range.map(|(a, b)| 0.5 * (a + b))).unwrap_or(1.0)).collect())];
    if searches.iter().any(|s| s.start.is_none()) {
        for _ in 0..64 * searches.len() {
            f.charge(env, 1)?;
            starts.push(searches.iter().map(|s| s.start.unwrap_or_else(|| s.range.map_or(1.0, |(a, b)| a + (b - a) * random.unit()))).collect());
        }
    }
    starts.sort_by(|a, b| f.at(a).total_cmp(&f.at(b)));
    let mut best: Option<(f64, Vec<f64>)> = None;
    for start in starts.into_iter().take(4) {
        let x = projected(f, start, &clamp, env)?;
        let y = f.at(&x);
        if best.as_ref().is_none_or(|b| y < b.0) {
            best = Some((y, x));
        }
    }
    match best {
        Some((y, x)) if y.is_finite() => Ok(x),
        _ => no_answer("no least value found in this range"),
    }
}

/// Downhill in a box: the variables at an end that push outwards rest, the others move freely.
fn projected(f: &Objective, start: Vec<f64>, clamp: &dyn Fn(Vec<f64>) -> Vec<f64>, env: &mut Env) -> Result<Vec<f64>> {
    let n = start.len();
    let mut x = start;
    let mut h: Mat<f64> = Mat::identity(n);
    let mut g = f.gradient(&x);
    let mut resting: Vec<bool> = Vec::new();
    for _ in 0..200 * (n + 5) {
        f.charge(env, n + 2)?;
        work(env, 8 * n * n)?;
        if !g.iter().all(|g| g.is_finite()) {
            break;
        }
        let y = f.at(&x);
        let rests: Vec<bool> = (0..n)
            .map(|i| {
                let mut to = x.clone();
                to[i] -= (1.0 + x[i].abs()) * g[i].signum() * 1e-6;
                clamp(to)[i] == x[i]
            })
            .collect();
        if rests != resting {
            // Another face of the box: what was learnt of its curvature no longer holds.
            h = Mat::identity(n);
            resting = rests;
        }
        let free = |v: &[f64]| -> Vec<f64> { v.iter().zip(&resting).map(|(v, r)| if *r { 0.0 } else { *v }).collect() };
        let down = free(&g);
        let mut d: Vec<f64> = free(&(0..n).map(|i| -inner(h.row(i), &down)).collect::<Vec<_>>());
        if inner(&d, &down) >= 0.0 {
            h = Mat::identity(n);
            d = down.iter().map(|g| -g).collect();
        }
        if d.iter().all(|d| *d == 0.0) {
            break;
        }
        let mut t = 1.0;
        let next = loop {
            f.charge(env, 1)?;
            let to = clamp(x.iter().zip(&d).map(|(x, d)| x + t * d).collect());
            let fall: f64 = inner(&down, &to.iter().zip(&x).map(|(a, b)| a - b).collect::<Vec<_>>());
            if f.at(&to) <= y + 1e-4 * fall && f.at(&to) < y {
                break Some(to);
            }
            t *= 0.5;
            if t < 1e-18 {
                break None;
            }
        };
        let Some(to) = next else { break };
        let gradient = f.gradient(&to);
        let s: Vec<f64> = to.iter().zip(&x).map(|(a, b)| a - b).collect();
        let u = free(&gradient.iter().zip(&g).map(|(a, b)| a - b).collect::<Vec<_>>());
        let along = inner(&s, &u);
        if along > 0.0 {
            let hu: Vec<f64> = (0..n).map(|i| inner(h.row(i), &u)).collect();
            let k = (1.0 + inner(&u, &hu) / along) / along;
            h = Mat::filled(n, n, |i, j| h.at(i, j) + k * s[i] * s[j] - (hu[i] * s[j] + s[i] * hu[j]) / along);
        }
        (x, g) = (to, gradient);
    }
    Ok(x)
}

// Fits

/// The rows of the data as `(inputs, output)`: `[[x, y], ...]`, or `[y, ...]` at 1, 2, 3.
fn read_points(data: &Expr, inputs: usize) -> Result<Vec<(Vec<f64>, f64)>> {
    let wrong = || MathsError::Argument(format!("the data are rows of {} numbers", inputs + 1));
    let t = Tensor::read(data).and_then(Tensor::numeric).ok_or_else(wrong)?;
    let Data::Real(v) = t.data else { return Err(wrong()) };
    if !v.iter().all(|x| x.is_finite()) {
        return bad("the data have a value that is not finite");
    }
    match t.shape[..] {
        [n] if n > 0 && inputs == 1 => Ok(v.into_iter().enumerate().map(|(i, y)| (vec![i as f64 + 1.0], y)).collect()),
        [n, width] if n > 0 && width == inputs + 1 => Ok(v.chunks_exact(width).map(|r| (r[..inputs].to_vec(), r[inputs])).collect()),
        _ => Err(wrong()),
    }
}

fn list_of(e: &Expr) -> Vec<Expr> {
    e.args_of("List").map_or_else(|| vec![e.clone()], <[Expr]>::to_vec)
}

/// A model with parameters, and the data that it should meet.
struct Fitting {
    program: NumProg,
    points: Vec<(Vec<f64>, f64)>,
    parameters: usize,
}

impl Fitting {
    fn inputs(&self, p: &[f64], x: &[f64]) -> Vec<f64> {
        p.iter().chain(x).copied().collect()
    }

    fn misses(&self, p: &[f64]) -> Vec<f64> {
        self.points.iter().map(|(x, y)| y - self.program.eval(&self.inputs(p, x))).collect()
    }

    fn slopes(&self, p: &[f64]) -> Mat<f64> {
        let (n, mut scratch, mut out) = (self.parameters, Vec::new(), [Dual::new(0.0, 0.0)]);
        let mut data = Vec::with_capacity(self.points.len() * n);
        for (x, _) in &self.points {
            let mut at: Vec<Dual> = self.inputs(p, x).into_iter().map(|x| Dual::new(x, 0.0)).collect();
            for j in 0..n {
                at[j].slope = 1.0;
                self.program.run(&at, &mut scratch, &mut out);
                at[j].slope = 0.0;
                data.push(out[0].slope);
            }
        }
        Mat::new(self.points.len(), n, data)
    }

    /// Levenberg and Marquardt's method: between Newton's step and a short one downhill. The sum of squares comes with it.
    fn descend(&self, start: Vec<f64>, env: &mut Env) -> Result<Option<(f64, Vec<f64>)>> {
        let (n, m) = (self.parameters, self.points.len());
        let cost = self.program.ops.len() * m;
        let square = |r: &[f64]| r.iter().map(|r| r * r).sum::<f64>();
        let mut p = start;
        let mut r = self.misses(&p);
        let mut sum = square(&r);
        if !sum.is_finite() {
            return Ok(None);
        }
        let (mut damping, mut quiet) = (1e-3, 0);
        for _ in 0..200 {
            work(env, cost * (n + 1))?;
            let j = self.slopes(&p);
            if !j.data.iter().all(|x| x.is_finite()) {
                return Ok(None);
            }
            let scale: Vec<f64> = (0..n).map(|c| (0..m).map(|i| j.at(i, c).powi(2)).sum::<f64>().sqrt()).map(|s| if s > 0.0 { s } else { 1.0 }).collect();
            let mut improved = false;
            while damping < 1e12 {
                work(env, cost)?;
                let a = Mat::filled(m + n, n, |i, c| if i < m { j.at(i, c) / scale[c] } else if i - m == c { f64::sqrt(damping) } else { 0.0 });
                let b = Mat::filled(m + n, 1, |i, _| if i < m { r[i] } else { 0.0 });
                let step = least_squares(&a, &b, env)?;
                let to: Vec<f64> = (0..n).map(|c| p[c] + step.at(c, 0) / scale[c]).collect();
                let misses = self.misses(&to);
                let next = square(&misses);
                if next <= sum {
                    // Two steps without a gain in the last digits end it.
                    quiet = if sum - next <= 1e-15 * sum { quiet + 1 } else { 0 };
                    improved = true;
                    (p, r, sum) = (to, misses, next);
                    damping = (damping * 0.1).max(1e-18);
                    break;
                }
                damping *= 8.0;
            }
            if !improved || quiet >= 2 || sum == 0.0 {
                break;
            }
        }
        Ok(Some((sum, p)))
    }

    /// Whether the slopes are the same everywhere, so that one descent finds the least sum.
    fn is_linear(&self, random: &mut Random) -> bool {
        let mut at = || self.slopes(&(0..self.parameters).map(|_| random.unit() * 4.0 - 2.0).collect::<Vec<_>>()).data;
        let (a, b) = (at(), at());
        a.iter().zip(&b).all(|(a, b)| (a - b).abs() <= 1e-12 * (a.abs() + b.abs()))
    }
}

/// `find_fit`, from the data, the model, its parameters and its variables: a rule for each parameter.
fn find_fit(args: &[Expr], env: &mut Env) -> Outcome {
    let [data, model, parameters, variables] = args else { return Ok(None) };
    let data = env.evaluate(data)?;
    let variables = bound(&list_of(variables));
    let (mut names, mut starts) = (Vec::new(), Vec::new());
    // {a, 1} alone is one parameter with a start.
    let all = match parameters.args_of("List") {
        Some([Expr::Sym(_), start]) if start.as_sym().is_none() && !start.is_list() => vec![parameters.clone()],
        _ => list_of(parameters),
    };
    for p in all {
        let (name, start) = match (&p, p.args_of("List")) {
            (Expr::Sym(s), _) => (*s, None),
            (_, Some([Expr::Sym(s), start])) => (*s, Some(number(&env.evaluate(start)?)?)),
            _ => return bad(format!("`{p}` is no parameter: write a, or a with a start")),
        };
        names.push(name);
        starts.push(start);
    }
    if variables.is_empty() || names.is_empty() {
        return bad("write find_fit(data, |x, a, b| model)");
    }
    let inputs: Vec<SymId> = names.iter().chain(&variables).copied().collect();
    let model = with_free(env, &inputs, &mut |env| env.evaluate(model))?;
    let fitting = Fitting { program: NumProg::compile(&[model], &inputs)?, points: read_points(&data, variables.len())?, parameters: names.len() };
    let mut random = Random::new(0);
    // Parameters without a start begin at 1, then at other sizes: a fit can end in a valley that is not the deepest.
    let tries = if starts.iter().all(Option::is_some) || fitting.is_linear(&mut random) { 1 } else { 40 };
    let whole: f64 = fitting.points.iter().map(|p| p.1 * p.1).sum();
    let mut best: Option<(f64, Vec<f64>)> = None;
    for i in 0..tries {
        let start = starts.iter().map(|s| s.unwrap_or_else(|| if i == 0 { 1.0 } else { 10f64.powf(random.unit() * 2.5 - 1.0) * if i > 20 && random.below(2) == 0 { -1.0 } else { 1.0 } })).collect();
        if let Some(found) = fitting.descend(start, env)? {
            if best.as_ref().is_none_or(|b| found.0 < b.0) {
                best = Some(found);
            }
        }
        if best.as_ref().is_some_and(|b| b.0 <= 1e-20 * whole) {
            break;
        }
    }
    let found = match best {
        Some((_, p)) => Ok(Expr::list(names.iter().zip(p).map(|(n, p)| Expr::rule(Expr::Sym(*n), Expr::Real(p))).collect::<Vec<_>>())),
        None => no_answer("the model has no value at the data: give the parameters a start"),
    };
    or_unevaluated(env, found)
}

/// A linear combination of functions, fitted.
struct Linear {
    basis: Vec<Expr>,
    variables: Vec<SymId>,
    points: Vec<(Vec<f64>, f64)>,
    design: Mat<f64>,
    coefficients: Vec<f64>,
}

fn fit_linear(args: &[Expr], constant: bool, env: &mut Env) -> Result<Option<Linear>> {
    let [data, basis, variables] = args else { return Ok(None) };
    let data = env.evaluate(data)?;
    let variables = bound(&list_of(variables));
    if variables.is_empty() {
        return bad("say which variables the functions have");
    }
    let mut basis = with_free(env, &variables, &mut |env| env.evaluate(basis))?.items().map_or_else(|| list_of(basis), |b| b.into_owned());
    if constant && !basis.iter().any(Expr::is_one) {
        basis.insert(0, Expr::one());
    }
    let points = read_points(&data, variables.len())?;
    let program = NumProg::compile(&basis, &variables)?;
    work(env, program.ops.len() * points.len())?;
    let design = Mat::new(points.len(), basis.len(), points.iter().flat_map(|(x, _)| program.eval_all(x)).collect());
    if !design.data.iter().all(|x: &f64| x.is_finite()) {
        return bad("a function has no value at the data");
    }
    let y = Mat::new(points.len(), 1, points.iter().map(|p| p.1).collect());
    // Columns of like length, so that a small one counts as much as a large one.
    let lengths: Vec<f64> = (0..basis.len()).map(|j| (0..points.len()).map(|i| design.at(i, j).powi(2)).sum::<f64>().sqrt()).map(|s| if s > 0.0 { s } else { 1.0 }).collect();
    let scaled = Mat::filled(points.len(), basis.len(), |i, j| design.at(i, j) / lengths[j]);
    let coefficients = least_squares(&scaled, &y, env)?.data.iter().zip(&lengths).map(|(c, l)| c / l).collect();
    Ok(Some(Linear { basis, variables, points, design, coefficients }))
}

impl Linear {
    fn expression(&self) -> Result<Expr> {
        plus(self.basis.iter().zip(&self.coefficients).map(|(b, c)| times([Expr::Real(*c), b.clone()])).collect::<Result<Vec<_>>>()?)
    }

    /// Everything a `FittedModel` answers, by name.
    fn model(&self, env: &mut Env) -> Result<Expr> {
        let (n, k) = (self.points.len(), self.basis.len());
        let fitted: Vec<f64> = (0..n).map(|i| inner(self.design.row(i), &self.coefficients)).collect();
        let residuals: Vec<f64> = self.points.iter().zip(&fitted).map(|(p, f)| p.1 - f).collect();
        let mean = self.points.iter().map(|p| p.1).sum::<f64>() / n as f64;
        let (left, all) = (inner(&residuals, &residuals), self.points.iter().map(|p| (p.1 - mean).powi(2)).sum::<f64>());
        let r2 = if all > 0.0 { 1.0 - left / all } else { 1.0 };
        let mut pairs = vec![
            ("BestFitParameters", Expr::vector(self.coefficients.clone())),
            ("FitResiduals", Expr::vector(residuals)),
            ("PredictedResponse", Expr::vector(fitted)),
            ("RSquared", Expr::Real(r2)),
        ];
        if n > k {
            // The spread of the coefficients: the diagonal of (X' X)^-1 times the variance that is left.
            let variance = left / (n - k) as f64;
            let d = svd(&self.design, env)?;
            let spread = (0..k).map(|i| (0..k).map(|j| (d.v.at(i, j) / d.sigma[j]).powi(2)).sum::<f64>());
            pairs.push(("AdjustedRSquared", Expr::Real(1.0 - (1.0 - r2) * (n - 1) as f64 / (n - k) as f64)));
            pairs.push(("EstimatedVariance", Expr::Real(variance)));
            pairs.push(("ParameterErrors", Expr::vector(spread.map(|s| (s * variance).sqrt()).collect())));
        }
        let names = Expr::list(self.variables.iter().map(|v| Expr::Sym(*v)).collect::<Vec<_>>());
        pairs.insert(0, ("Function", Expr::call("Function", [names, self.expression()?])));
        Ok(Expr::call("FittedModel", [Expr::Assoc(pairs.into_iter().map(|(k, v)| (Expr::string(k), v)).collect())]))
    }
}

/// `fitted_model(...)(x)`, or a property by its name.
fn ask_model(params: &[Expr], args: &[Expr], env: &mut Env) -> Outcome {
    let [Expr::Assoc(pairs)] = params else { return Ok(None) };
    let property = |name: &str| pairs.iter().find(|p| matches!(&p.0, Expr::Str(s) if **s == *name)).map(|p| p.1.clone());
    let Some(function) = property("Function") else { return Ok(None) };
    match args {
        [Expr::Str(name)] if **name == *"BestFit" => Ok(function.args_of("Function").and_then(|f| f.get(1)).cloned()),
        [Expr::Str(name)] => match property(name) {
            Some(value) => Ok(Some(value)),
            None => bad(format!("a fitted model has no \"{}\"", crate::syntax::names::of_head(name))),
        },
        _ => env.apply(&function, args.to_vec()).map(Some),
    }
}

// Interpolation

/// The slopes at the knots of the smooth cubic pieces whose second derivative is 0 at both ends.
fn natural_slopes(x: &[f64], y: &[f64]) -> Vec<f64> {
    let n = x.len();
    let h: Vec<f64> = x.windows(2).map(|w| w[1] - w[0]).collect();
    let rise: Vec<f64> = y.windows(2).zip(&h).map(|(w, h)| (w[1] - w[0]) / h).collect();
    // Each inner knot: s[i-1]/h[i-1] + 2 (1/h[i-1] + 1/h[i]) s[i] + s[i+1]/h[i] = 3 (rise[i-1]/h[i-1] + rise[i]/h[i]).
    let (mut above, mut right) = (vec![0.0; n], vec![0.0; n]);
    for i in 0..n {
        let (l, r) = (if i > 0 { 1.0 / h[i - 1] } else { 0.0 }, if i + 1 < n { 1.0 / h[i] } else { 0.0 });
        let value = 3.0 * (if i > 0 { rise[i - 1] * l } else { 0.0 } + if i + 1 < n { rise[i] * r } else { 0.0 });
        let (last, before) = if i > 0 { (above[i - 1], right[i - 1]) } else { (0.0, 0.0) };
        let pivot = 2.0 * (l + r) - l * last;
        above[i] = r / pivot;
        right[i] = (value - l * before) / pivot;
    }
    for i in (0..n - 1).rev() {
        right[i] -= above[i] * right[i + 1];
    }
    right
}

fn interpolation(args: &[Expr], env: &mut Env) -> Outcome {
    let (args, options) = split_options(args)?;
    let [data] = args else { return Ok(None) };
    let mut order = 3;
    for (name, value) in options {
        match (name, value.as_i64()) {
            ("InterpolationOrder", Some(n @ (1 | 3))) => order = n,
            ("InterpolationOrder", _) => return bad("interpolation_order is 1 or 3"),
            _ => return unknown_option(name),
        }
    }
    let mut points: Vec<(f64, f64)> = read_points(data, 1)?.into_iter().map(|(x, y)| (x[0], y)).collect();
    env.charge(points.len() as u64)?;
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    points.dedup();
    if points.len() < 2 || points.windows(2).any(|w| w[0].0 == w[1].0) {
        return bad("Interpolation takes at least two points, one for each x");
    }
    let (x, y): (Vec<f64>, Vec<f64>) = points.into_iter().unzip();
    let (x, y, slopes) = if order == 3 {
        let slopes = natural_slopes(&x, &y);
        (x, y, slopes)
    } else {
        // An inner knot stands twice, once with the slope of each side.
        let twice = |v: &[f64]| v.windows(2).flat_map(|w| [w[0], w[1]]).collect::<Vec<_>>();
        let slopes = (1..x.len()).map(|i| (y[i] - y[i - 1]) / (x[i] - x[i - 1])).flat_map(|s| [s, s]).collect();
        (twice(&x), twice(&y), slopes)
    };
    Ok(Some(Expr::call("InterpolatingFunction", [Expr::vector(x), Expr::vector(y), Expr::vector(slopes)])))
}

// Linear programs

/// The simplex tableau: rows of `coefficients | right side`, each solved for its basic column.
struct Tableau {
    rows: Vec<Vec<BigRat>>,
    basis: Vec<usize>,
}

impl Tableau {
    fn pivot(&mut self, r: usize, c: usize, costs: &mut [BigRat], env: &mut Env) -> Result<()> {
        work(env, 4 * (self.rows.len() + 1) * costs.len())?;
        let k = self.rows[r][c].recip()?;
        self.rows[r].iter_mut().for_each(|x| *x = &*x * &k);
        let row = self.rows[r].clone();
        let clear = |other: &mut [BigRat]| {
            let k = other[c].clone();
            if !k.is_zero() {
                other.iter_mut().zip(&row).filter(|(_, p)| !p.is_zero()).for_each(|(x, p)| *x = &*x - &(&k * p));
            }
        };
        self.rows.iter_mut().enumerate().filter(|(i, _)| *i != r).for_each(|(_, row)| clear(row));
        clear(costs);
        self.basis[r] = c;
        Ok(())
    }

    /// Lowers `costs` over the first `columns`; false when it falls for ever. Bland's choice of the first column and row
    /// never comes back to the same corner.
    fn descend(&mut self, costs: &mut [BigRat], columns: usize, env: &mut Env) -> Result<bool> {
        let last = costs.len() - 1;
        while let Some(c) = (0..columns).find(|&c| costs[c].is_negative()) {
            let mut leaving: Option<(BigRat, usize)> = None;
            for (r, row) in self.rows.iter().enumerate() {
                if row[c].signum() > 0 {
                    let ratio = row[last].div(&row[c])?;
                    if leaving.as_ref().is_none_or(|(best, b)| ratio < *best || ratio == *best && self.basis[r] < self.basis[*b]) {
                        leaving = Some((ratio, r));
                    }
                }
            }
            let Some((_, r)) = leaving else { return Ok(false) };
            self.pivot(r, c, costs, env)?;
        }
        Ok(true)
    }
}

/// The least `c.x` with `m.x >= b`, `== b` or `<= b` by the sign of `senses`, and `x >= 0`.
fn linear_program(c: &[BigRat], m: &Mat<BigRat>, b: &[BigRat], senses: &[i64], env: &mut Env) -> Result<Vec<BigRat>> {
    let (n, k) = (c.len(), m.rows);
    // Columns: the variables, a slack for each row, an artificial one for each row, the right side.
    let width = n + 2 * k + 1;
    let mut t = Tableau { rows: Vec::with_capacity(k), basis: Vec::with_capacity(k) };
    for r in 0..k {
        let turn = b[r].is_negative() || b[r].is_zero() && senses[r] > 0;
        let signed = |x: &BigRat| if turn { &BigRat::zero() - x } else { x.clone() };
        let slack = if turn { senses[r] } else { -senses[r] };
        let mut row = vec![BigRat::zero(); width];
        row.iter_mut().zip(m.row(r)).for_each(|(x, a)| *x = signed(a));
        row[n + r] = BigRat::from_i64(slack);
        row[n + k + r] = BigRat::one();
        row[width - 1] = signed(&b[r]);
        t.basis.push(if slack > 0 { n + r } else { n + k + r });
        t.rows.push(row);
    }
    // First to a corner of the region: the artificial columns down to 0.
    let mut costs = vec![BigRat::zero(); width];
    for (row, basic) in t.rows.iter().zip(&t.basis) {
        if *basic >= n + k {
            costs.iter_mut().zip(row).for_each(|(c, x)| *c = &*c - x);
        }
    }
    t.descend(&mut costs, n + k, env)?;
    if !costs[width - 1].is_zero() {
        return no_answer("no point satisfies every condition");
    }
    let mut r = 0;
    while r < t.rows.len() {
        if t.basis[r] >= n + k {
            match (0..n + k).find(|&c| !t.rows[r][c].is_zero()) {
                Some(c) => t.pivot(r, c, &mut costs, env)?,
                None => {
                    // The row says nothing new.
                    t.rows.remove(r);
                    t.basis.remove(r);
                    continue;
                }
            }
        }
        r += 1;
    }
    let mut costs = vec![BigRat::zero(); width];
    costs[..n].clone_from_slice(c);
    for (row, basic) in t.rows.iter().zip(&t.basis) {
        let k = costs[*basic].clone();
        if !k.is_zero() {
            costs.iter_mut().zip(row).for_each(|(c, x)| *c = &*c - &(&k * x));
        }
    }
    if !t.descend(&mut costs, n + k, env)? {
        return no_answer("the objective has no least value: it falls for ever");
    }
    let mut x = vec![BigRat::zero(); n];
    for (row, basic) in t.rows.into_iter().zip(t.basis) {
        if let (true, Some(value)) = (basic < n, row.into_iter().next_back()) {
            x[basic] = value;
        }
    }
    Ok(x)
}

/// The numbers of a tensor as exact ones, and whether they were.
fn exact_values(e: &Expr) -> Option<(Vec<usize>, Vec<BigRat>, bool)> {
    let t = Tensor::read(e)?;
    let (values, exact) = match t.data {
        Data::Exact(v) => (v, true),
        Data::Real(v) => (v.into_iter().map(BigRat::from_f64).collect::<Option<_>>()?, false),
        other => (other.into_exprs().iter().map(|e| BigRat::from_f64(to_real(e)?)).collect::<Option<_>>()?, false),
    };
    Some((t.shape, values, exact))
}

fn linear_programming(args: &[Expr], env: &mut Env) -> Outcome {
    let [c, m, b] = args else { return Ok(None) };
    let (Some((c_shape, c, c_exact)), Some((m_shape, m, m_exact)), Some((b_shape, b, b_exact))) = (exact_values(c), exact_values(m), exact_values(b)) else { return Ok(None) };
    let [k, n] = m_shape[..] else { return bad("linear_programming(c, m, b) takes a matrix m") };
    // {b, s}: s is 1 for >=, 0 for == and -1 for <=.
    let (b, senses): (Vec<BigRat>, Vec<i64>) = match b_shape[..] {
        [_] => (b, vec![1; k]),
        [_, 2] => b.chunks_exact(2).map(|p| (p[0].clone(), i64::from(p[1].signum()))).unzip(),
        _ => return bad("b is a list of numbers or of {number, sign}"),
    };
    if c_shape != [n] || b.len() != k {
        return bad("c has a number for each column of m, b one for each row");
    }
    let found = linear_program(&c, &Mat { rows: k, cols: n, data: m }, &b, &senses, env).map(|x| {
        let data = if c_exact && m_exact && b_exact { Data::Exact(x) } else { Data::Real(x.iter().map(BigRat::to_f64).collect()) };
        Tensor { shape: vec![n], data }.into_expr()
    });
    or_unevaluated(env, found)
}

fn register(r: &mut Registry) {
    let hold = Attributes::HOLD_ALL;
    r.with("FindMinimum", hold, "find_minimum(|x| f, start), find_minimum(|x| f, a..b), find_minimum(|x, y| f, [1, 2]): the least value, and where", |env, args| optimum(args, 1.0, env));
    r.with("FindMaximum", hold, "find_maximum(|x| f, start), find_maximum(|x| f, a..b), find_maximum(|x, y| f, [1, 2]): the greatest value, and where", |env, args| optimum(args, -1.0, env));
    r.with("FindFit", hold, "find_fit(data, |x, a, b| model): the parameters with the least squares, from starts [1, 2] if given", |env, args| find_fit(args, env));
    r.with("Fit", hold, "fit(data, |x| [1, x, x**2]): the combination of the functions with the least squares", |env, args| match fit_linear(args, false, env)? {
        Some(fit) => fit.expression().map(Some),
        None => Ok(None),
    });
    r.with("LinearModelFit", hold, "linear_model_fit(data, |x| [x, x**2]): a model m with m(x), m(\"best_fit\"), m(\"r_squared\"), ...", |env, args| match fit_linear(args, true, env)? {
        Some(fit) => fit.model(env).map(Some),
        None => Ok(None),
    });
    r.operator("FittedModel", Attributes::NONE, "fitted_model(...)(x): a fitted model at x", |env, params, args| ask_model(params, args, env));
    r.function("Interpolation", "interpolation([[x, y], ...]), interpolation([[x, y], ...], {interpolation_order: 1}): a function through the points", |env, args| interpolation(args, env));
    r.function("LinearProgramming", "linear_programming(c, m, b): the x >= 0 with the least dot(c, x) and dot(m, x) >= b", |env, args| linear_programming(args, env));
}
