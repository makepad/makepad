//! Functions as curves: sampling that bends where the function does, and says where it is not continuous.
//!
//! [`curve`] never joins the two sides of a pole or a jump. The places where a function can break are read off its
//! operations (a denominator that vanishes, a comparison that turns, a whole part that steps) and located to the last
//! digit; then the limits from both sides tell a [`Gap::Hole`] from a [`Gap::Jump`] or a [`Gap::Pole`].

//!
//! What the other plots share is here too: [`Sampler`] evaluates expressions at points, [`Options`] reads a plot's options,
//! and [`robust_range`] finds the heights worth showing.

use crate::syntax::names;
use super::expr::{self, options, wrong};
use super::{Aspect, AxisScale, Color, ColorMap, CurveRun, Directive, Frame2, Frame3, Gap, Graphic, Graphic2D, Node2, Point2, Seg, Size};
use crate::cas::{calculus::real_bound, held};
use crate::error::{MathsError, Result};
use crate::expr::arith::to_quantity;
use crate::expr::numeric::{to_complex, to_real, NumOp, NumProg, F1, F2};
use crate::expr::{Attributes, Env, Expr, Registry, SymId};
use crate::num::{convert, Cx, Quantity, ScalarVal, UnitExpr};

/// Registers plots of held functions: `"Name" => generator, "help";` with a generator
/// `fn(&mut Env, &Expr, &[Expr]) -> Result<Graphic>` of the function and the evaluated ranges and options.
macro_rules! held_plots {
    ($r:ident, $($name:literal => $make:expr, $help:literal;)*) => {
        $($r.with($name, crate::expr::Attributes::HOLD_ALL, $help, |env, args| {
            crate::cas::held(env, args, |env, e, specs| {
                let made = $make(env, e, specs);
                super::expr::complete(env, made)
            })
        });)*
    };
}

/// Registers pictures of values: like `held_plots`, with every argument evaluated and no variables.
macro_rules! data_plots {
    ($r:ident, $($name:literal => $make:expr, $help:literal;)*) => {
        $($r.function($name, $help, |env, args| {
            let Some((data, rest)) = args.split_first() else { return Ok(None) };
            let made = $make(env, data, rest);
            super::expr::complete(env, made)
        });)*
    };
}
pub(super) use {data_plots, held_plots};

pub(super) fn register(r: &mut Registry) {
    macro_rules! curves {
        ($($name:literal $x:ident $y:ident $help:literal;)*) => {
            $(r.with($name, Attributes::HOLD_ALL, $help, |env, args| {
                held(env, args, |env, e, specs| plot(env, $name, [AxisScale::$x, AxisScale::$y], e, specs))
            });)*
        };
    }
    curves! {
        "Plot" Linear Linear "plot(|x| f, a..b), plot(|x| [f, g, ...], a..b, options): curves over x";
        "LogPlot" Linear Log "log_plot(|x| f, a..b): curves with a logarithmic height";
        "LogLinearPlot" Log Linear "log_linear_plot(|x| f, a..b): curves over a logarithmic x";
        "LogLogPlot" Log Log "log_log_plot(|x| f, a..b): curves on two logarithmic axes";
    }
}

/// Expressions as functions of several variables: compiled if they can be, else evaluated at each point.
///
/// An evaluation that has to stop (fuel, cancel) makes every later value NaN; [`Sampler::finish`] tells.
pub(super) struct Sampler<'e> {
    pub env: &'e mut Env,
    exprs: Vec<Expr>,
    inputs: Vec<SymId>,
    program: Option<NumProg>,
    /// Whether real values need complex numbers on the way: always, or where real ones fail.
    imaginary: bool,
    complex: bool,
    scratch: (Vec<f64>, Vec<Cx>),
    stopped: Option<MathsError>,
}

/// A complex value as the real one it is but for rounding.
fn real_part(z: Cx) -> f64 {
    if z.im.abs() <= 1e-9 * z.re.abs().max(1e-3) { z.re } else { f64::NAN }
}

impl<'e> Sampler<'e> {
    /// `probe` is a point of the domain. Fails where the functions have no numbers there for want of a definition.
    pub fn new(env: &'e mut Env, exprs: &[Expr], inputs: &[SymId], probe: &[f64]) -> Result<Self> {
        let program = NumProg::compile(exprs, inputs).ok();
        let imaginary = program.as_ref().is_some_and(NumProg::uses_imaginary);
        let has_complex = |op: &NumOp| matches!(op, NumOp::Closure(..)) || matches!(op, NumOp::External(f, _) if f.complex.is_some());
        let complex = imaginary || program.as_ref().is_some_and(|p| p.ops.iter().any(has_complex));
        if program.is_none() {
            for e in exprs {
                let value = inputs.iter().zip(probe).fold(e.clone(), |e, (x, at)| e.replace_sym(*x, &Expr::Real(*at)));
                let value = env.evaluate(&value)?;
                if let Some(x) = value.variables().into_iter().find(|x| !matches!(x.name(), "ComplexInfinity" | "Undefined")) {
                    return wrong(format!("`{}` has no value to plot with", x.name()));
                }
                if matches!(value, Expr::Call(..)) && to_complex(&value).is_none() {
                    return wrong(format!("`{value}` is not a number"));
                }
            }
        }
        Ok(Sampler { env, exprs: exprs.to_vec(), inputs: inputs.to_vec(), program, imaginary, complex, scratch: Default::default(), stopped: None })
    }

    fn pay(&mut self) -> bool {
        if self.stopped.is_none() {
            let cost = self.program.as_ref().map_or(1, |p| p.ops.len() as u64);
            self.stopped = self.env.charge(cost).err();
        }
        self.stopped.is_none()
    }

    /// The value of expression `i` with `values` for the inputs.
    fn evaluate(&mut self, i: usize, values: &[Expr]) -> Option<Expr> {
        let e = self.inputs.iter().zip(values).fold(self.exprs[i].clone(), |e, (x, v)| e.replace_sym(*x, v));
        match self.env.evaluate(&e) {
            Ok(value) => Some(value),
            Err(error) => {
                if error.is_stop() {
                    self.stopped = Some(error);
                }
                None
            }
        }
    }

    /// The values at a point; NaN where there is no real one.
    pub fn at<const N: usize>(&mut self, x: &[f64]) -> [f64; N] {
        let mut out = [f64::NAN; N];
        if !self.pay() {
            return out;
        }
        let Some(program) = &self.program else {
            let values: Vec<Expr> = x.iter().map(|x| Expr::Real(*x)).collect();
            for (i, y) in out.iter_mut().enumerate().take(self.exprs.len()) {
                if let Some(value) = self.evaluate(i, &values) {
                    *y = to_real(&value).or_else(|| to_complex(&value).map(real_part)).unwrap_or(f64::NAN);
                }
            }
            return out;
        };
        if !self.imaginary {
            program.run(x, &mut self.scratch.0, &mut out);
        }
        if self.complex && out.iter().any(|y| y.is_nan()) {
            let z: Vec<Cx> = x.iter().map(|x| Cx::real(*x)).collect();
            let mut w = [Cx::real(f64::NAN); N];
            program.run(&z, &mut self.scratch.1, &mut w);
            for (y, w) in out.iter_mut().zip(w) {
                if y.is_nan() {
                    *y = real_part(w);
                }
            }
        }
        out
    }

    /// The first value at a point.
    pub fn value(&mut self, x: &[f64]) -> f64 {
        self.at::<1>(x)[0]
    }

    /// The first value for a complex number: NaN where there is none, infinite at a pole.
    pub fn complex(&mut self, z: Cx) -> Cx {
        let nothing = Cx::real(f64::NAN);
        if !self.pay() {
            return nothing;
        }
        if let Some(program) = &self.program {
            let mut w = [nothing];
            program.run(&[z], &mut self.scratch.1, &mut w);
            // A division by an exact zero.
            return if w[0].re.is_infinite() || w[0].im.is_infinite() { Cx::real(f64::INFINITY) } else { w[0] };
        }
        match self.evaluate(0, &[Expr::complex(z)]) {
            Some(value) if value.is_sym("ComplexInfinity") || value.is_sym("Infinity") => Cx::real(f64::INFINITY),
            Some(value) => to_complex(&value).unwrap_or(nothing),
            None => nothing,
        }
    }

    /// Fails if the evaluation was stopped on the way.
    pub fn finish(self) -> Result<()> {
        self.stopped.map_or(Ok(()), Err)
    }
}

/// The options of a plot: the plot takes its own, and the rest are its frame's.
pub(super) struct Options {
    plot: &'static str,
    given: Vec<(&'static str, Expr)>,
}

impl Options {
    pub fn new(plot: &'static str, args: &[Expr]) -> Result<Options> {
        Ok(Options { plot, given: options(args)? })
    }

    /// The value of an option, `None` for one that is `Automatic` or not given.
    pub fn take(&mut self, name: &str) -> Option<Expr> {
        let at = self.given.iter().position(|o| o.0 == name)?;
        let value = self.given.remove(at).1;
        // The first of two counts.
        self.given.retain(|o| o.0 != name);
        (!value.is_sym("Automatic")).then_some(value)
    }

    /// Whether an option is given at all, `Automatic` included.
    pub fn given(&self, name: &str) -> bool {
        self.given.iter().any(|o| o.0 == name)
    }

    pub fn flag(&mut self, name: &str, usual: bool) -> Result<bool> {
        self.take(name).map_or(Ok(usual), |e| expr::yes(&e))
    }

    /// A whole number of at least `least`.
    pub fn count(&mut self, name: &str, usual: usize, least: usize) -> Result<usize> {
        self.take(name).map_or(Ok(usual), |e| count(name, &e, least))
    }

    /// One whole number for all of `N` directions, or a list with one for each.
    pub fn counts<const N: usize>(&mut self, name: &str, usual: usize, least: usize) -> Result<[usize; N]> {
        let Some(e) = self.take(name) else { return Ok([usual; N]) };
        match e.items() {
            Some(each) if each.len() == N => {
                let each = each.iter().map(|e| count(name, e, least)).collect::<Result<Vec<_>>>()?;
                Ok(std::array::from_fn(|i| each[i]))
            }
            Some(_) => wrong(format!("{} takes one number, or {N}", names::of_head(name))),
            None => Ok([count(name, &e, least)?; N]),
        }
    }

    /// The styles of `PlotStyle` and the like: one for each curve, over and over.
    pub fn styles(&mut self, name: &str) -> Result<Vec<Vec<Directive>>> {
        match self.take(name) {
            Some(e) => e.items().map_or_else(|| vec![e.clone()], |i| i.into_owned()).iter().map(expr::style).collect(),
            None => Ok(Vec::new()),
        }
    }

    /// `ColorFunction` as colours for the numbers from 0 to 1: a map's name, a list of colours, or a function of the number.
    pub fn color_map(&mut self, env: &mut Env, usual: ColorMap) -> Result<ColorMap> {
        let Some(e) = self.take("ColorFunction") else { return Ok(usual) };
        if let Some(map) = ColorMap::from_expr(&e) {
            return Ok(map);
        }
        let known = matches!(e.as_call(), Some(("Function" | "Closure", _))) || e.as_sym().is_some();
        if !known {
            return wrong(format!("`{e}` is no colour function: {}, a list of colours, or a function", ColorMap::NAMED.map(|m| m.0).join(", ")));
        }
        const STEPS: usize = 64;
        let colors = (0..=STEPS).map(|i| color_of(env, &e, &[i as f64 / STEPS as f64])).collect::<Result<_>>()?;
        Ok(ColorMap::Custom(colors))
    }

    /// Gives the options left to the frame.
    pub fn frame2(self, frame: &mut Frame2) -> Result<()> {
        for (name, value) in self.given {
            if !frame.set(name, &value)? {
                return wrong(format!("`{}` is no option of {}", names::of_head(name), names::of_head(self.plot)));
            }
        }
        Ok(())
    }

    pub fn frame3(self, frame: &mut Frame3) -> Result<()> {
        for (name, value) in self.given {
            if !frame.set(name, &value)? {
                return wrong(format!("`{}` is no option of {}", names::of_head(name), names::of_head(self.plot)));
            }
        }
        Ok(())
    }

    /// Fails on any option left.
    pub fn none_left(self) -> Result<()> {
        self.frame2(&mut Frame2::default())
    }
}

fn count(name: &str, e: &Expr, least: usize) -> Result<usize> {
    match e.as_i64().and_then(|n| usize::try_from(n).ok()) {
        Some(n) if n >= least => Ok(n),
        _ => wrong(format!("{} is a whole number from {least}, not `{e}`", names::of_head(name))),
    }
}

/// The colour a colour function gives for numbers.
pub(super) fn color_of(env: &mut Env, f: &Expr, args: &[f64]) -> Result<Color> {
    let made = env.apply(f, args.iter().map(|x| Expr::Real(*x)).collect())?;
    expr::color(&made)
}

/// The directives for curve `i`: its own colour, the `usual` ones, then what the options say.
pub(super) fn styled(i: usize, usual: &[Directive], styles: &[Vec<Directive>]) -> Vec<Directive> {
    let mut out = vec![Directive::Color(Color::of_series(i))];
    out.extend_from_slice(usual);
    if !styles.is_empty() {
        out.extend_from_slice(&styles[i % styles.len()]);
    }
    out
}

/// The elements of a list, or the one thing given.
pub(super) fn each(e: &Expr) -> Vec<Expr> {
    e.items().map_or_else(|| vec![e.clone()], |i| i.into_owned())
}

/// The ends of the values, or those of their bulk where a few (at a pole) are far off.
pub(super) fn robust_range(values: impl Iterator<Item = f64>) -> Option<[f64; 2]> {
    let mut all: Vec<f64> = values.filter(|v| v.is_finite()).collect();
    if all.is_empty() {
        return None;
    }
    all.sort_by(f64::total_cmp);
    let at = |share: f64| all[((all.len() - 1) as f64 * share).round() as usize];
    let (lo, hi, low, high) = (at(0.0), at(1.0), at(0.03), at(0.97));
    let bulk = high - low;
    // Where nearly all values are one, the few others are what there is to see.
    if bulk <= 1e-9 * low.abs().max(high.abs()) {
        return Some([lo, hi]);
    }
    Some([if low - lo > 3.0 * bulk { low - 0.1 * bulk } else { lo }, if hi - high > 3.0 * bulk { high + 0.1 * bulk } else { hi }])
}

/// A plot's variable and its range, with the unit its ends are given in.
pub(super) struct Range {
    pub x: SymId,
    pub lo: f64,
    pub hi: f64,
    pub unit: Option<UnitExpr>,
}

pub(super) fn unit_of(q: &Quantity) -> Result<UnitExpr> {
    q.unit_hint.clone().map_or_else(|| UnitExpr::parse(&q.dim.units()), Ok)
}

/// The value of `e` in `unit`, if it is a quantity of that kind.
pub(super) fn magnitude(e: &Expr, unit: &UnitExpr) -> Option<f64> {
    convert(&to_quantity(e)?, unit).ok().map(|q| q.value.to_f64())
}

fn has_quantity(e: &Expr) -> bool {
    matches!(e, Expr::Quantity(_)) || e.any_child(&mut has_quantity)
}

/// `[x, from, to]` with finite ends in order, which may be quantities.
pub(super) fn range(spec: &Expr) -> Result<Range> {
    let Some([Expr::Sym(x), a, b]) = spec.args_of("List") else { return wrong(format!("`{spec}` is not a range: write `from..to`")) };
    let unit = [a, b].into_iter().find_map(|e| if let Expr::Quantity(q) = e { Some(unit_of(q)) } else { None }).transpose()?;
    let end = |e: &Expr| match &unit {
        // 0 is 0 in every unit but one with its own zero.
        Some(u) if !(e.is_zero() && u.is_linear()) => magnitude(e, u).ok_or_else(|| MathsError::Argument(format!("the ends of `{spec}` differ in their units"))),
        _ => real_bound(e),
    };
    let (lo, hi) = (end(a)?, end(b)?);
    if !(lo < hi) || !(hi - lo).is_finite() {
        return wrong(format!("`{spec}` is not a range from left to right"));
    }
    Ok(Range { x: *x, lo, hi, unit })
}

/// `N` ranges in front of a plot's options, each in plain numbers.
pub(super) fn ranges<'a, const N: usize>(plot: &str, specs: &'a [Expr]) -> Result<([Range; N], &'a [Expr])> {
    if specs.len() < N {
        return wrong(format!("{} takes {N} range{} `from..to`", names::of_head(plot), if N == 1 { "" } else { "s" }));
    }
    let found = specs[..N].iter().map(|s| {
        let r = range(s)?;
        if r.unit.is_some() { wrong(format!("the range `{s}` takes plain numbers here")) } else { Ok(r) }
    }).collect::<Result<Vec<_>>>()?;
    let found = found.try_into().or_else(|_| wrong("the ranges are incomplete"))?;
    Ok((found, &specs[N..]))
}

/// A curve and the heights worth showing.
#[derive(Clone, Debug, Default)]
pub struct Sampled {
    pub run: CurveRun,
    /// All heights, or those of the bulk of the curve beside a pole; `None` without any point.
    pub heights: Option<[f64; 2]>,
}

/// A place where an operation can break the function: its key differs on both sides.
#[derive(Clone, Copy)]
enum Guard {
    /// The function has no value where this operation is 0.
    Zero(u32),
    /// The tangent of this operation: no value at odd multiples of a quarter turn.
    Tangent(u32),
    /// An operation whose value steps.
    Step(u32),
    /// The multiple that `Mod[a, b]` removes.
    Whole(u32, u32),
    /// The sign of an operation, with a value also at 0.
    Sign(u32),
}

impl Guard {
    fn of(p: &NumProg) -> Vec<Guard> {
        let guard = |(i, op): (usize, &NumOp)| {
            Some(match op {
                NumOp::F2(F2::Div, _, b) => Guard::Zero(*b),
                NumOp::F2(F2::Pow, b, _) | NumOp::F1(F1::Ln, b) => Guard::Zero(*b),
                NumOp::PowInt(b, n) if *n < 0 => Guard::Zero(*b),
                NumOp::F1(F1::Tan, a) => Guard::Tangent(*a),
                NumOp::F1(F1::Floor | F1::Ceil | F1::Round | F1::Sign | F1::Not, _) | NumOp::F2(F2::Lt | F2::Le | F2::Eq, ..) => Guard::Step(i as u32),
                NumOp::F2(F2::Mod, a, b) => Guard::Whole(*a, *b),
                NumOp::F2(F2::Atan2, a, _) => Guard::Sign(*a),
                _ => return None,
            })
        };
        // A constant denominator breaks nothing.
        p.ops.iter().enumerate().filter_map(guard).filter(|g| !matches!(g, Guard::Zero(i) if matches!(p.ops[*i as usize], NumOp::Const { .. }))).collect()
    }

    fn key(self, values: &[f64]) -> f64 {
        let at = |i: u32| values[i as usize];
        match self {
            Guard::Zero(i) | Guard::Sign(i) => if at(i) == 0.0 { 0.0 } else { at(i).signum() },
            Guard::Tangent(i) => (at(i) / std::f64::consts::PI + 0.5).floor(),
            Guard::Step(i) => at(i),
            Guard::Whole(a, b) => (at(a) / at(b)).floor(),
        }
    }
}

/// A function to sample: `f(x)`, and where its operations could break it.
trait Function {
    fn at(&mut self, x: f64) -> f64;
    fn guards(&self) -> usize {
        0
    }
    /// The key of guard `g` at `x`: it changes where the function may break.
    fn key(&mut self, _g: usize, _x: f64) -> f64 {
        0.0
    }
    /// How far guard `g` is from 0 at `x`, for a guard that a zero breaks.
    fn distance(&mut self, _g: usize, _x: f64) -> Option<f64> {
        None
    }
    /// Whether the function has no value where guard `g` changes.
    fn excluded(&self, _g: usize) -> bool {
        false
    }
}

struct Program<'a> {
    program: &'a NumProg,
    guards: Vec<Guard>,
    inputs: Vec<f64>,
    values: Vec<f64>,
}

impl<'a> Program<'a> {
    fn new(program: &'a NumProg, params: &[f64]) -> Self {
        let mut inputs = vec![0.0];
        inputs.extend(params);
        Program { program, guards: Guard::of(program), inputs, values: Vec::with_capacity(program.ops.len()) }
    }

    fn run(&mut self, x: f64) -> f64 {
        self.inputs[0] = x;
        let mut y = [f64::NAN];
        self.program.run(&self.inputs, &mut self.values, &mut y);
        y[0]
    }
}

impl Function for Program<'_> {
    fn at(&mut self, x: f64) -> f64 {
        self.run(x)
    }

    fn guards(&self) -> usize {
        self.guards.len()
    }

    fn key(&mut self, g: usize, x: f64) -> f64 {
        self.run(x);
        self.guards[g].key(&self.values)
    }

    fn distance(&mut self, g: usize, x: f64) -> Option<f64> {
        let Guard::Zero(i) = self.guards[g] else { return None };
        self.run(x);
        Some(self.values[i as usize].abs())
    }

    fn excluded(&self, g: usize) -> bool {
        matches!(self.guards[g], Guard::Zero(_) | Guard::Tangent(_))
    }
}

struct Closure<'a>(&'a mut dyn FnMut(f64) -> f64);

impl Function for Closure<'_> {
    fn at(&mut self, x: f64) -> f64 {
        (self.0)(x)
    }
}

/// Samples the first output of `f` over its first input, with `params` for the others: call it again with other values to
/// follow a slider, without compiling anything.
pub fn curve(f: &NumProg, params: &[f64], range: [f64; 2]) -> Sampled {
    sample(&mut Program::new(f, params), range)
}

/// Samples any function. Jumps and poles are found where the values show them; a single missing point is not.
pub fn curve_of(f: &mut dyn FnMut(f64) -> f64, range: [f64; 2]) -> Sampled {
    sample(&mut Closure(f), range)
}

/// Samples in the first look, before the curve's bends ask for more.
const FIRST: usize = 192;
/// How often an interval of the first look halves for a bend.
const DEPTH: u32 = 10;

/// Where the function may break, and whether it lacks a value there.
#[derive(Clone, Copy)]
struct Break {
    x: f64,
    excluded: bool,
}

/// What the function does beside a point.
#[derive(Clone, Copy, PartialEq)]
enum Side {
    Limit(f64),
    Infinite,
    /// No values, or none that settle.
    Nothing,
}

fn sample(f: &mut dyn Function, [lo, hi]: [f64; 2]) -> Sampled {
    sample_from(f, [lo, hi], FIRST)
}

fn sample_from(f: &mut dyn Function, [lo, hi]: [f64; 2], first: usize) -> Sampled {
    if !(lo < hi) || !(hi - lo).is_finite() {
        return Sampled::default();
    }
    let place = |i: usize| if i == first { hi } else { lo + (hi - lo) * i as f64 / first as f64 };
    let xs: Vec<f64> = (0..=first).map(place).collect();
    let mut ys: Vec<f64> = xs.iter().map(|x| f.at(*x)).filter(|y| y.is_finite()).collect();
    ys.sort_by(f64::total_cmp);
    // The bulk of the heights, which a pole does not stretch.
    let bulk = |share: f64| ys.get(((ys.len().max(1) - 1) as f64 * share).round() as usize).copied().unwrap_or(0.0);
    let (low, high) = (bulk(0.05), bulk(0.95));
    let span = if high > low { high - low } else { low.abs().max(1.0) * 1e-3 };

    let mut breaks = Vec::new();
    for g in 0..f.guards() {
        find_breaks(f, g, &xs, &mut breaks);
    }
    let mut look = Look { span, window: [low - 20.0 * span, high + 20.0 * span], suspects: Vec::new() };
    let mut out = look.trace(f, &xs, &mut breaks);
    if !look.suspects.is_empty() {
        // Steep even at the finest step: a break that no operation announced.
        let found = std::mem::take(&mut look.suspects);
        // Beside a break found before, a step is what cancellation leaves of the function.
        let near = 1e-5 * (hi - lo);
        let new: Vec<Break> = found.into_iter().filter(|x| breaks.iter().all(|b| (b.x - x).abs() > near)).map(|x| Break { x, excluded: false }).collect();
        breaks.extend(new);
        out = look.trace(f, &xs, &mut breaks);
    }
    let poles = out.gaps.iter().any(|g| matches!(g, Gap::Pole { .. }));
    let all = out.segs.iter().flat_map(|s| &s.points).fold([f64::INFINITY, f64::NEG_INFINITY], |[a, b], p| [a.min(p[1]), b.max(p[1])]);
    let heights = if poles && high > low { Some([low, high]) } else { (all[0] <= all[1]).then_some(all) };
    Sampled { run: out, heights }
}

/// Halves `[a, b]`, whose ends differ in `key`, down to neighbouring numbers.
pub(super) fn bisect(mut a: f64, mut b: f64, key: &mut dyn FnMut(f64) -> f64) -> (f64, f64) {
    let first = key(a);
    loop {
        let m = a + (b - a) / 2.0;
        if m <= a || m >= b {
            return (a, b);
        }
        // NaN differs from everything, and from itself: compare the bits.
        if key(m).to_bits() == first.to_bits() { a = m } else { b = m }
    }
}

/// The one of two neighbouring numbers that is shorter to write: 2 rather than 1.9999999999999998.
pub(super) fn rounder(a: f64, b: f64) -> f64 {
    if a.to_string().len() < b.to_string().len() { a } else { b }
}

fn find_breaks(f: &mut dyn Function, g: usize, xs: &[f64], out: &mut Vec<Break>) {
    let excluded = f.excluded(g);
    let keys: Vec<f64> = xs.iter().map(|x| f.key(g, *x)).collect();
    for i in 1..xs.len() {
        let same = |a: f64, b: f64| a == b || a.is_nan() && b.is_nan();
        if !same(keys[i - 1], keys[i]) {
            // A zero right at a sample, which underflow may widen: the sample is the place.
            if let Some(k) = [i - 1, i].into_iter().find(|k| f.distance(g, xs[*k]) == Some(0.0)) {
                out.push(Break { x: xs[k], excluded: false });
                continue;
            }
            // Two steps within one interval of the first look show as one, at the picture's resolution.
            let (a, b) = bisect(xs[i - 1], xs[i], &mut |x| f.key(g, x));
            let x = match (f.distance(g, a), f.distance(g, b)) {
                (Some(da), Some(db)) if da != db => if da < db { a } else { b },
                _ => rounder(a, b),
            };
            out.push(Break { x, excluded: excluded && f.distance(g, x) != Some(0.0) });
        } else if i + 1 < xs.len() && same(keys[i], keys[i + 1]) {
            // A zero that is touched, not crossed: x^2.
            let (Some(d0), Some(d1), Some(d2)) = (f.distance(g, xs[i - 1]), f.distance(g, xs[i]), f.distance(g, xs[i + 1])) else { continue };
            if !(d1 <= d0 && d1 < d2) {
                continue;
            }
            let (mut a, mut b) = (xs[i - 1], xs[i + 1]);
            for _ in 0..100 {
                let (m, n) = (a + (b - a) / 3.0, b - (b - a) / 3.0);
                if f.distance(g, m) <= f.distance(g, n) { b = n } else { a = m }
            }
            let mut x = a + (b - a) / 2.0;
            // The bottom is flat: a round number in it is as good a minimum.
            for digits in (6..=12).rev() {
                let round = format!("{x:.digits$}").parse().unwrap_or(x);
                if f.distance(g, round) <= f.distance(g, x) {
                    x = round;
                }
            }
            let least = f.distance(g, x).unwrap_or(f64::NAN);
            if least <= 1e-10 * d0.max(d2) {
                out.push(Break { x, excluded: excluded && least != 0.0 });
            }
        }
    }
}

struct Look {
    span: f64,
    /// Beyond these heights a curve needs no detail.
    window: [f64; 2],
    suspects: Vec<f64>,
}

impl Look {
    fn trace(&mut self, f: &mut dyn Function, xs: &[f64], breaks: &mut Vec<Break>) -> CurveRun {
        let (lo, hi) = (xs[0], xs[xs.len() - 1]);
        breaks.sort_by(|a, b| a.x.total_cmp(&b.x));
        // One place found through several operations: excluded if any of them says so.
        let near = 1e-13 * (hi - lo);
        breaks.dedup_by(|b, a| {
            let same = b.x - a.x <= near;
            if same {
                a.excluded |= b.excluded;
            }
            same
        });
        let mut out = CurveRun::default();
        let mut from = (lo, Side::Nothing);
        for i in 0..breaks.len() {
            let c = breaks[i];
            let before = if i == 0 { lo } else { breaks[i - 1].x };
            let after = breaks.get(i + 1).map_or(hi, |b| b.x);
            let left = if c.x > before { self.side(f, c.x, before - c.x) } else { Side::Nothing };
            let right = if after > c.x { self.side(f, c.x, after - c.x) } else { Side::Nothing };
            let own = Some(f.at(c.x)).filter(|y| y.is_finite() && !c.excluded);
            let close = |a: f64, b: f64| (a - b).abs() <= 1e-6 * self.span.max(a.abs());
            let filled = |gap: &mut Vec<Gap>, y: f64| gap.push(Gap::Filled { at: [c.x, y] });
            match (left, right) {
                (Side::Limit(l), Side::Limit(r)) if close(l, r) => match own {
                    // Nothing breaks here after all, though the slope may.
                    Some(y) if close(y, l) => {}
                    _ => {
                        out.gaps.push(Gap::Hole { at: [c.x, l + (r - l) / 2.0] });
                        own.into_iter().for_each(|y| filled(&mut out.gaps, y));
                    }
                },
                (Side::Limit(l), Side::Limit(r)) => {
                    out.gaps.push(Gap::Jump { x: c.x, left: l, right: r });
                    own.into_iter().for_each(|y| filled(&mut out.gaps, y));
                }
                (Side::Infinite, _) | (_, Side::Infinite) => {
                    out.gaps.push(Gap::Pole { x: c.x });
                    own.into_iter().for_each(|y| filled(&mut out.gaps, y));
                }
                // The end of the range or of the domain: open unless the function has its value there.
                (Side::Limit(y), Side::Nothing) | (Side::Nothing, Side::Limit(y)) => {
                    if own.is_none_or(|own| !close(own, y)) {
                        out.gaps.push(Gap::Hole { at: [c.x, y] });
                        own.into_iter().for_each(|y| filled(&mut out.gaps, y));
                    }
                }
                (Side::Nothing, Side::Nothing) => {}
            }
            self.piece(f, xs, from, (c.x, left), &mut out.segs);
            from = (c.x, right);
        }
        self.piece(f, xs, from, (hi, Side::Nothing), &mut out.segs);
        out
    }

    /// How `f` behaves next to `c`, towards `c + reach`.
    fn side(&self, f: &mut dyn Function, c: f64, reach: f64) -> Side {
        let h = 1e-3 * reach;
        let y: [f64; 4] = std::array::from_fn(|k| f.at(c + h / 64f64.powi(k as i32)));
        if y[2..].iter().any(|y| y.is_nan()) {
            return Side::Nothing;
        }
        if y.iter().any(|y| y.is_infinite()) {
            return Side::Infinite;
        }
        let d = [(y[1] - y[0]).abs(), (y[2] - y[1]).abs(), (y[3] - y[2]).abs()];
        if d[1] <= 0.5 * d[0] || d[1] <= 1e-3 * self.span {
            // Where the function is smooth beside `c`, three points extrapolate; else the closest one has to do.
            let smooth = (8.0 * f.at(c + h / 4.0) - 6.0 * f.at(c + h / 2.0) + y[0]) / 3.0;
            return Side::Limit(if (smooth - y[1]).abs() <= 0.05 * d[0] + 1e-6 * self.span { smooth } else { y[3] });
        }
        let grows = y.windows(2).all(|w| w[1].abs() > w[0].abs()) && d[2] >= 0.5 * d[1];
        if grows { Side::Infinite } else { Side::Nothing }
    }

    /// The curve between two breaks, as one piece or, where the function has no values, several.
    fn piece(&mut self, f: &mut dyn Function, xs: &[f64], (a, from): (f64, Side), (b, to): (f64, Side), segs: &mut Vec<Seg>) {
        if b <= a {
            return;
        }
        // Towards a pole the steps shrink with the distance.
        let mut points: Vec<f64> = xs.iter().copied().filter(|x| *x > a && *x < b).collect();
        let towards = |points: &mut Vec<f64>, f: &mut dyn Function, c: f64, reach: f64| {
            let mut h = reach / 2.0;
            for _ in 0..40 {
                let y = f.at(c + h);
                points.push(c + h);
                if y < self.window[0] || y > self.window[1] {
                    break;
                }
                h /= 2.0;
            }
        };
        let step = (b - a).min((xs[xs.len() - 1] - xs[0]) / (xs.len() - 1) as f64);
        if from == Side::Infinite {
            towards(&mut points, f, a, step);
        }
        if to == Side::Infinite {
            towards(&mut points, f, b, -step);
        }
        // A short piece between two breaks has its bends too.
        points.extend((1..8).map(|k| a + (b - a) * k as f64 / 8.0));
        // Next to a limit the function may be all rounding error; the limit stands for it.
        let near = 1e-6 * (xs[xs.len() - 1] - xs[0]).min(b - a);
        let room = |side: Side| if let Side::Limit(_) = side { near } else { 0.0 };
        points.retain(|x| *x > a + room(from) && *x < b - room(to));
        points.sort_by(f64::total_cmp);
        points.dedup();

        let end = |side: Side, x: f64, edge: bool, f: &mut dyn Function| match side {
            Side::Limit(y) => Some([x, y]),
            // The ends of the range itself.
            Side::Nothing if edge => Some([x, f.at(x)]),
            _ => None,
        };
        let first = end(from, a, a == xs[0], f);
        let last = end(to, b, b == xs[xs.len() - 1], f);
        let path: Vec<Point2> = first.into_iter().chain(points.into_iter().map(|x| [x, f.at(x)])).chain(last).collect();
        let mut seg = Vec::new();
        let mut finish = |seg: &mut Vec<Point2>| {
            if seg.len() > 1 {
                segs.push(Seg { points: std::mem::take(seg) });
            }
            seg.clear();
        };
        for (i, p) in path.iter().enumerate() {
            let known = p[1].is_finite();
            if let Some(q) = i.checked_sub(1).map(|i| path[i]) {
                match (q[1].is_finite(), known) {
                    (true, true) => self.refine(f, q, *p, 0, &mut seg),
                    // The edge of the domain, to the last digit.
                    (true, false) | (false, true) => {
                        let (x, y) = bisect(q[0], p[0], &mut |x| if f.at(x).is_finite() { 1.0 } else { 0.0 });
                        let edge = if known { y } else { x };
                        let edge = [edge, f.at(edge)];
                        if known {
                            seg.push(edge);
                            self.refine(f, edge, *p, 0, &mut seg);
                        } else {
                            self.refine(f, q, edge, 0, &mut seg);
                            seg.push(edge);
                            finish(&mut seg);
                        }
                    }
                    (false, false) => {}
                }
            }
            if known && seg.last() != Some(p) {
                seg.push(*p);
            }
        }
        finish(&mut seg);
    }

    /// Adds the points between `a` and `b` that a straight line would miss.
    fn refine(&mut self, f: &mut dyn Function, a: Point2, b: Point2, depth: u32, out: &mut Vec<Point2>) {
        // Off the middle, where an inflection does not hide.
        let x = a[0] + 0.45 * (b[0] - a[0]);
        if x <= a[0] || x >= b[0] {
            return;
        }
        let y = f.at(x);
        let [low, high] = self.window;
        if !y.is_finite() || [a[1], y, b[1]].iter().all(|y| *y < low) || [a[1], y, b[1]].iter().all(|y| *y > high) {
            return;
        }
        if (y - (a[1] + 0.45 * (b[1] - a[1]))).abs() <= 5e-4 * self.span {
            return;
        }
        if depth == DEPTH {
            if (b[1] - a[1]).abs() > 0.2 * self.span {
                self.suspect(f, a, b);
            }
            return;
        }
        let m = [x, y];
        self.refine(f, a, m, depth + 1, out);
        out.push(m);
        self.refine(f, m, b, depth + 1, out);
    }

    /// Follows a steep step inwards: a slope flattens, a jump stays.
    fn suspect(&mut self, f: &mut dyn Function, mut a: Point2, mut b: Point2) {
        let whole = (b[1] - a[1]).abs();
        loop {
            let x = a[0] + (b[0] - a[0]) / 2.0;
            if x <= a[0] || x >= b[0] {
                break;
            }
            let m = [x, f.at(x)];
            if (m[1] - a[1]).abs() > (b[1] - m[1]).abs() { b = m } else { a = m }
        }
        if (b[1] - a[1]).abs() > 0.5 * whole {
            self.suspects.push(rounder(a[0], b[0]));
        }
    }
}

/// One function over a range, on axes of these scales, with the unit of its values. Compiled if it can be, else evaluated
/// at each point.
fn sample_expr(env: &mut Env, e: &Expr, r: &Range, [sx, sy]: [AxisScale; 2], first: usize) -> Result<(Sampled, Option<UnitExpr>)> {
    // Sampled where they lie: along a logarithmic axis the function is that of the logarithm.
    let ends = [sx.place(r.lo), sx.place(r.hi)];
    let mut sampled = None;
    if r.unit.is_none() && !has_quantity(e) {
        let mut placed = if sx == AxisScale::Log { e.replace_sym(r.x, &Expr::call("Power", [Expr::int(10), Expr::Sym(r.x)])) } else { e.clone() };
        if sy == AxisScale::Log {
            placed = Expr::call("Log", [Expr::int(10), placed]);
        }
        if let Ok(program) = NumProg::compile(std::slice::from_ref(&placed), &[r.x]) {
            if !program.uses_imaginary() {
                env.charge((program.ops.len() * first) as u64)?;
                sampled = Some(sample_from(&mut Program::new(&program, &[]), ends, first));
            }
        }
    }
    let mut unit = None;
    if sampled.is_none() {
        let input = |at: f64| match &r.unit {
            Some(u) => Quantity::new(ScalarVal::Real(at), u.clone()).map_or(Expr::Real(f64::NAN), Expr::quantity),
            None => Expr::Real(at),
        };
        // What the values are is seen in the first one that has a number.
        for k in [0.382, 0.618, 0.1, 0.9, 0.0, 1.0] {
            let y = env.substitute(e, r.x, &input(sx.value(ends[0] + k * (ends[1] - ends[0]))))?;
            if let Some(other) = y.variables().into_iter().find(|v| v.name() != "ComplexInfinity") {
                return wrong(format!("`{}` has no value to plot with", other.name()));
            }
            if let Expr::Quantity(q) = &y {
                unit = Some(unit_of(q)?);
            }
            if unit.is_some() || to_real(&y).is_some() {
                break;
            }
        }
        let mut stopped = None;
        let mut f = |at: f64| {
            if stopped.is_some() {
                return f64::NAN;
            }
            let y = match env.substitute(e, r.x, &input(sx.value(at))) {
                Ok(y) => y,
                Err(error) => {
                    if error.is_stop() {
                        stopped = Some(error);
                    }
                    return f64::NAN;
                }
            };
            let y = match &unit {
                Some(u) => magnitude(&y, u),
                None => to_real(&y).or_else(|| to_complex(&y).map(real_part)),
            };
            y.map_or(f64::NAN, |y| sy.place(y))
        };
        let found = sample_from(&mut Closure(&mut f), ends, first);
        if let Some(error) = stopped {
            return Err(error);
        }
        sampled = Some(found);
    }
    let mut sampled = sampled.unwrap_or_default();
    if [sx, sy] != [AxisScale::Linear; 2] {
        let at = |p: &mut Point2| *p = [sx.value(p[0]), sy.value(p[1])];
        sampled.run.segs.iter_mut().flat_map(|s| &mut s.points).for_each(at);
        for gap in &mut sampled.run.gaps {
            match gap {
                Gap::Hole { at: p } | Gap::Filled { at: p } => at(p),
                Gap::Jump { x, left, right } => (*x, *left, *right) = (sx.value(*x), sy.value(*left), sy.value(*right)),
                Gap::Pole { x } => *x = sx.value(*x),
            }
        }
        sampled.heights = sampled.heights.map(|h| h.map(|y| sy.value(y)));
    }
    Ok((sampled, unit))
}

/// The frame of a plot unless its options say otherwise.
pub(super) fn plot_frame() -> Frame2 {
    // The golden section.
    Frame2 { axes: true, aspect: Aspect::Ratio(0.618), ..Default::default() }
}

/// Where the filling under a curve ends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Fill {
    Axis,
    Bottom,
    Top,
    Level(f64),
    /// Another curve, from 0.
    Curve(usize),
}

impl Fill {
    fn of(e: &Expr) -> Result<Fill> {
        if let Some([other]) = e.items().as_deref() {
            return Ok(Fill::Curve(count("the number of a curve", other, 1)? - 1));
        }
        Ok(match e.as_sym().map(SymId::name) {
            Some("Axis") => Fill::Axis,
            Some("Bottom") => Fill::Bottom,
            Some("Top") => Fill::Top,
            _ => Fill::Level(expr::number(e).or_else(|_| wrong(format!("`{e}` is no filling: \"axis\", \"bottom\", \"top\", a height or [curve]")))?),
        })
    }

    /// `Filling` for `n` curves: one for all of them, or `[[1, "axis"], [2, [3]]]`.
    pub fn read(option: Option<Expr>, n: usize) -> Result<Vec<Option<Fill>>> {
        let mut out = vec![None; n];
        let Some(e) = option.filter(|e| !e.is_sym("None")) else { return Ok(out) };
        match e.args_of("List") {
            Some(rules) => {
                for rule in rules {
                    let Some([which, to]) = rule.args_of("Rule") else { return wrong(format!("`{rule}` is no filling: write [1, \"axis\"] or [1, [2]]")) };
                    let which = count("the number of a curve", which, 1)? - 1;
                    let to = Fill::of(to)?;
                    if which >= n || matches!(to, Fill::Curve(c) if c >= n) {
                        return wrong(format!("`{rule}`: there are {n} curves"));
                    }
                    out[which] = Some(to);
                }
            }
            None => out = vec![Some(Fill::of(&e)?); n],
        }
        Ok(out)
    }

    /// The height it fills to at `x`, given what the picture shows and the other curves.
    pub fn level(self, x: f64, y: [f64; 2], scale: AxisScale, curves: &[Vec<Vec<Point2>>]) -> Option<f64> {
        Some(match self {
            // A logarithmic axis has no 0: the bottom is as close as it gets.
            Fill::Axis if scale == AxisScale::Log => y[0],
            Fill::Axis => 0.0,
            Fill::Bottom => y[0],
            Fill::Top => y[1],
            Fill::Level(y) => y,
            Fill::Curve(c) => curves[c].iter().find_map(|line| height_at(line, x))?,
        })
    }
}

/// The height of a line of ascending points at `x`.
fn height_at(line: &[Point2], x: f64) -> Option<f64> {
    let i = line.partition_point(|p| p[0] < x);
    let b = line.get(i)?;
    if b[0] == x {
        return Some(b[1]);
    }
    let a = line.get(i.checked_sub(1)?)?;
    Some(a[1] + (b[1] - a[1]) * (x - a[0]) / (b[0] - a[0]))
}

/// The areas between a line of ascending points and the heights `level` gives: a simple polygon between any two crossings.
pub(super) fn area(line: &[Point2], level: &dyn Fn(f64) -> Option<f64>) -> Vec<Vec<Point2>> {
    let mut out = Vec::new();
    let (mut top, mut bottom): (Vec<Point2>, Vec<Point2>) = Default::default();
    let mut close = |top: &mut Vec<Point2>, bottom: &mut Vec<Point2>| {
        if top.iter().zip(bottom.iter()).any(|(a, b)| a[1] != b[1]) && top.len() > 1 {
            // Where the two meet, one point is enough.
            if top.last() == bottom.last() {
                bottom.pop();
            }
            if top.first() == bottom.first() {
                bottom.remove(0);
            }
            out.push(top.drain(..).chain(bottom.drain(..).rev()).collect());
        }
        top.clear();
        bottom.clear();
    };
    for p in line {
        let Some(base) = level(p[0]).filter(|b| b.is_finite()) else {
            close(&mut top, &mut bottom);
            continue;
        };
        if let (Some(a), Some(b)) = (top.last().copied(), bottom.last().copied()) {
            let (before, after) = (a[1] - b[1], p[1] - base);
            if before * after < 0.0 {
                let t = before / (before - after);
                let cross = [a[0] + (p[0] - a[0]) * t, a[1] + (p[1] - a[1]) * t];
                top.push(cross);
                bottom.push(cross);
                close(&mut top, &mut bottom);
                top.push(cross);
                bottom.push(cross);
            }
        }
        top.push(*p);
        bottom.push([p[0], base]);
    }
    close(&mut top, &mut bottom);
    out
}

/// Gives an axis the name of its unit unless it has a label.
pub(super) fn label_unit(axis: &mut super::Axis, unit: Option<&UnitExpr>) {
    if let (None, Some(unit)) = (&axis.label, unit) {
        axis.label = Some(Expr::string(&unit.to_string()));
    }
}

fn plot(env: &mut Env, name: &'static str, scales: [AxisScale; 2], e: &Expr, specs: &[Expr]) -> Result<Option<Expr>> {
    let made = curves_over(env, name, scales, e, specs);
    expr::complete(env, made)
}

fn curves_over(env: &mut Env, name: &'static str, scales: [AxisScale; 2], e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let Some((spec, rest)) = specs.split_first() else { return wrong(format!("{}(|x| f, from..to)", names::of_head(name))) };
    let x = range(spec)?;
    let mut options = Options::new(name, rest)?;
    let mut frame = plot_frame();
    [frame.x.scale, frame.y.scale] = scales;
    let functions = each(e);
    let styles = options.styles("PlotStyle")?;
    let filling = Fill::read(options.take("Filling"), functions.len())?;
    let fill_style = options.take("FillingStyle").map(|e| expr::style(&e)).transpose()?;
    let first = options.count("PlotPoints", FIRST, 2)?;
    match options.take("PlotLegends") {
        Some(Expr::Str(s)) if &*s == "Expressions" => frame.legend.clone_from(&functions),
        Some(e) if !e.is_sym("None") => frame.legend = each(&e),
        _ => {}
    }
    options.frame2(&mut frame)?;
    let scales = [frame.x.scale, frame.y.scale];
    if scales[0] == AxisScale::Log && x.lo <= 0.0 {
        return wrong(format!("a logarithmic axis starts above 0, not at {}", x.lo));
    }

    let (mut runs, mut heights, mut unit) = (Vec::new(), None::<[f64; 2]>, None::<UnitExpr>);
    for f in &functions {
        let (mut sampled, its) = sample_expr(env, f, &x, scales, first)?;
        if let (Some(all), Some(its)) = (&unit, &its) {
            // Curves in cm and in m share an axis.
            let scale = |y: f64| Quantity::new(ScalarVal::Real(y), its.clone()).and_then(|q| convert(&q, all)).map(|q| q.value.to_f64());
            if scale(1.0).is_err() {
                return wrong(format!("one axis cannot show both `{all}` and `{its}`"));
            }
            let to = |y: &mut f64| *y = scale(*y).unwrap_or(f64::NAN);
            sampled.run.segs.iter_mut().flat_map(|s| &mut s.points).for_each(|p| to(&mut p[1]));
            for gap in &mut sampled.run.gaps {
                match gap {
                    Gap::Hole { at } | Gap::Filled { at } => to(&mut at[1]),
                    Gap::Jump { left, right, .. } => [left, right].into_iter().for_each(to),
                    Gap::Pole { .. } => {}
                }
            }
            sampled.heights.iter_mut().flatten().for_each(to);
        }
        unit = unit.or(its);
        if let Some([a, b]) = sampled.heights {
            heights = Some(heights.map_or([a, b], |[c, d]| [a.min(c), b.max(d)]));
        }
        runs.push(sampled.run);
    }
    label_unit(&mut frame.x, x.unit.as_ref());
    label_unit(&mut frame.y, unit.as_ref());
    if filling.contains(&Some(Fill::Axis)) && scales[1] == AxisScale::Linear {
        heights = heights.map(|[a, b]| [a.min(0.0), b.max(0.0)]);
    }
    frame.x.range = frame.x.range.or(Some([x.lo, x.hi]));
    frame.y.range = frame.y.range.or(heights.map(|h| super::padded(h, frame.y.scale)));

    let usual = [Directive::Thickness(Size::Points(2.0))];
    let mut nodes = Vec::with_capacity(functions.len());
    if let (Some(shown), true) = (frame.y.range, filling.iter().any(Option::is_some)) {
        let lines: Vec<Vec<Vec<Point2>>> = runs.iter().map(|r| r.segs.iter().map(|s| s.points.clone()).collect()).collect();
        for (i, fill) in filling.iter().enumerate() {
            let Some(fill) = fill else { continue };
            // Filling goes no further than the picture, also beside a pole.
            let inside = |p: &Point2| [p[0], p[1].clamp(shown[0], shown[1])];
            let level = |x: f64| fill.level(x, shown, scales[1], &lines).map(|y| y.clamp(shown[0], shown[1]));
            let mut style = styled(i, &[], &styles);
            style.push(Directive::Opacity(0.2));
            style.extend(fill_style.iter().flatten().cloned());
            let areas = lines[i].iter().flat_map(|line| area(&line.iter().map(inside).collect::<Vec<_>>(), &level));
            let areas: Vec<Node2> = areas.map(Node2::Polygon).collect();
            nodes.push(Node2::Group(style.into_iter().map(Node2::Style).chain(areas).collect()));
        }
    }
    for (i, run) in runs.into_iter().enumerate() {
        nodes.push(Node2::Group(styled(i, &usual, &styles).into_iter().map(Node2::Style).chain([Node2::Curve(run)]).collect()));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}
