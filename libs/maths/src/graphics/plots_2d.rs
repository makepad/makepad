//! Curves given by a parameter or an angle, and sets of numbers on a line.

use super::expr::wrong;
use super::plots::{bisect, each, held_plots, ranges, robust_range, rounder, styled, Options, Sampler};
use super::{Aspect, AxisScale, Color, CurveRun, Directive, Frame2, Gap, Graphic, Graphic2D, Label, Node2, Point2, Round, Seg, Size};
use crate::error::{MathsError, Result};
use crate::expr::arith::minus;
use crate::expr::numeric::{to_real, NumProg};
use crate::expr::{Env, Expr, Registry, SymId};

pub(super) fn register(r: &mut Registry) {
    held_plots! { r,
        "ParametricPlot" => parametric_plot, "parametric_plot(|t| [fx, fy], a..b), parametric_plot(|t| [[fx, fy], ...], a..b): the curve a point draws";
        "PolarPlot" => polar_plot, "polar_plot(|theta| r, a..b): a distance from the origin over the angle";
        "NumberLinePlot" => number_line_plot, "number_line_plot(|x| condition, a..b), number_line_plot([x1, x2, ...]): numbers on a line";
    }
}

/// Samples in the first look along a path.
pub(super) const FIRST: usize = 240;

/// The path of a point: more samples where it bends, and a new piece where it jumps or has no place.
pub(super) fn path<const N: usize>(f: &mut dyn FnMut(f64) -> [f64; N], [lo, hi]: [f64; 2], first: usize) -> Vec<Vec<[f64; N]>> {
    type At<const N: usize> = (f64, [f64; N]);
    struct Look<'a, const N: usize> {
        f: &'a mut dyn FnMut(f64) -> [f64; N],
        span: f64,
        out: Vec<Vec<[f64; N]>>,
    }
    fn known<const N: usize>(p: &[f64; N]) -> bool {
        p.iter().all(|x| x.is_finite())
    }
    fn distance<const N: usize>(a: &[f64; N], b: &[f64; N]) -> f64 {
        a.iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum::<f64>().sqrt()
    }
    impl<const N: usize> Look<'_, N> {
        fn put(&mut self, p: [f64; N]) {
            if let Some(line) = self.out.last_mut() {
                if line.last() != Some(&p) {
                    line.push(p);
                }
            }
        }

        fn between(&mut self, a: At<N>, b: At<N>, depth: u32) {
            // Off the middle, where a symmetric bend does not hide.
            let t = a.0 + 0.45 * (b.0 - a.0);
            if t <= a.0 || t >= b.0 {
                return;
            }
            let m = (self.f)(t);
            let chord: f64 = (0..N).map(|i| (b.1[i] - a.1[i]).powi(2)).sum();
            let along: f64 = (0..N).map(|i| (m[i] - a.1[i]) * (b.1[i] - a.1[i])).sum();
            let foot = if chord > 0.0 { (along / chord).clamp(0.0, 1.0) } else { 0.0 };
            let off = distance(&m, &std::array::from_fn(|i| a.1[i] + foot * (b.1[i] - a.1[i])));
            if known(&m) && off <= 4e-4 * self.span && chord.sqrt() < 0.1 * self.span {
                return;
            }
            if depth == 12 {
                if chord.sqrt() > 0.02 * self.span {
                    self.out.push(Vec::new());
                }
                return;
            }
            if !known(&m) {
                self.out.push(Vec::new());
                return;
            }
            self.between(a, (t, m), depth + 1);
            self.put(m);
            self.between((t, m), b, depth + 1);
        }
    }
    let samples: Vec<At<N>> = (0..=first).map(|i| if i == first { hi } else { lo + (hi - lo) * i as f64 / first as f64 }).map(|t| (t, f(t))).collect();
    let span = (0..N).filter_map(|i| robust_range(samples.iter().map(|s| s.1[i]))).map(|[a, b]| b - a).fold(0.0, f64::max);
    let mut look = Look { f, span: if span > 0.0 { span } else { 1.0 }, out: vec![Vec::new()] };
    for (i, s) in samples.iter().enumerate() {
        if let Some(before) = i.checked_sub(1).map(|i| samples[i]) {
            match (known(&before.1), known(&s.1)) {
                (true, true) => look.between(before, *s, 0),
                (false, false) => {}
                (was, _) => {
                    // The end of the domain, to the last digit.
                    let (a, b) = bisect(before.0, s.0, &mut |t| if known(&(look.f)(t)) { 1.0 } else { 0.0 });
                    let end = if was { a } else { b };
                    let end = (end, (look.f)(end));
                    if was {
                        look.between(before, end, 0);
                        look.put(end.1);
                        look.out.push(Vec::new());
                    } else {
                        look.put(end.1);
                        look.between(end, *s, 0);
                    }
                }
            }
        }
        if known(&s.1) {
            look.put(s.1);
        }
    }
    look.out.retain(|l| l.len() > 1);
    look.out
}

/// Functions of a list with `N` components each: `[f, g]` alone, or a list of such.
pub(super) fn vectors<const N: usize>(plot: &str, e: &Expr) -> Result<Vec<Vec<Expr>>> {
    let one = |e: &Expr| e.items().filter(|i| i.len() == N && !i.iter().any(Expr::is_list)).map(|i| i.into_owned());
    if let Some(alone) = one(e) {
        return Ok(vec![alone]);
    }
    let found = e.items().filter(|i| !i.is_empty()).and_then(|i| i.iter().map(one).collect::<Option<Vec<_>>>());
    found.ok_or_else(|| MathsError::Argument(format!("{plot} takes {N} functions in a list, or a list of such, not `{e}`")))
}

fn curves(styles: &[Vec<Directive>], i: usize, lines: Vec<Vec<Point2>>) -> Node2 {
    let style = styled(i, &[Directive::Thickness(Size::Points(2.0))], styles);
    Node2::Group(style.into_iter().map(Node2::Style).chain(lines.into_iter().map(Node2::Line)).collect())
}

/// The frame of curves in a plane where both directions count the same.
fn plane_frame() -> Frame2 {
    Frame2 { axes: true, aspect: Aspect::Equal, ..Default::default() }
}

/// Keeps the ends of a curve that runs off (`1/t`) from setting the scale.
fn frame_curves(frame: &mut Frame2, lines: &[Vec<Point2>]) {
    for (i, axis) in [&mut frame.x, &mut frame.y].into_iter().enumerate() {
        let all = || lines.iter().flatten().map(|p| p[i]);
        let whole = all().fold([f64::INFINITY, f64::NEG_INFINITY], |[a, b], v| [a.min(v), b.max(v)]);
        let shown = robust_range(all());
        if axis.range.is_none() && shown != Some(whole) {
            axis.range = shown.map(|r| super::padded(r, axis.scale));
        }
    }
}

fn parametric_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let ([t], rest) = ranges::<1>("ParametricPlot", specs)?;
    let mut options = Options::new("ParametricPlot", rest)?;
    let styles = options.styles("PlotStyle")?;
    let first = options.count("PlotPoints", FIRST, 2)?;
    let mut frame = plane_frame();
    options.frame2(&mut frame)?;
    let (mut nodes, mut all) = (Vec::new(), Vec::new());
    for (i, xy) in vectors::<2>("ParametricPlot", e)?.iter().enumerate() {
        let mut f = Sampler::new(env, xy, &[t.x], &[t.lo + 0.382 * (t.hi - t.lo)])?;
        let lines = path(&mut |t| f.at::<2>(&[t]), [t.lo, t.hi], first);
        f.finish()?;
        all.extend_from_slice(&lines);
        nodes.push(curves(&styles, i, lines));
    }
    if all.is_empty() {
        return wrong(format!("`{e}` has no real points in this range"));
    }
    frame_curves(&mut frame, &all);
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

fn polar_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let ([angle], rest) = ranges::<1>("PolarPlot", specs)?;
    let mut options = Options::new("PolarPlot", rest)?;
    let styles = options.styles("PlotStyle")?;
    let first = options.count("PlotPoints", FIRST, 2)?;
    let grid = options.given("PolarGridLines") && options.take("PolarGridLines").is_none_or(|e| e == Expr::Bool(true) || e.is_sym("All"));
    let mut frame = plane_frame();
    frame.axes = !grid;
    options.frame2(&mut frame)?;
    let (mut nodes, mut all) = (Vec::new(), Vec::new());
    for (i, r) in each(e).iter().enumerate() {
        let mut f = Sampler::new(env, std::slice::from_ref(r), &[angle.x], &[angle.lo + 0.382 * (angle.hi - angle.lo)])?;
        let lines = path(&mut |t| {
            let r = f.value(&[t]);
            [r * t.cos(), r * t.sin()]
        }, [angle.lo, angle.hi], first);
        f.finish()?;
        all.extend_from_slice(&lines);
        nodes.push(curves(&styles, i, lines));
    }
    if all.is_empty() {
        return wrong(format!("`{e}` has no real distances in this range"));
    }
    if grid {
        let far = robust_range(all.iter().flatten().map(|p| p[0].hypot(p[1]))).map_or(1.0, |r| r[1]);
        nodes.insert(0, polar_grid(far));
    }
    frame_curves(&mut frame, &all);
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// Circles at round distances up to `far`, and a spoke every 30 degrees.
fn polar_grid(far: f64) -> Node2 {
    let mut rings: Vec<f64> = AxisScale::Linear.ticks(0.0, far, 4).into_iter().filter(|r| *r > 0.0).collect();
    let step = rings.first().copied().unwrap_or(far);
    if rings.last().is_none_or(|r| *r < far) {
        rings.push(rings.last().map_or(far, |r| r + step));
    }
    let edge = rings.last().copied().unwrap_or(far);
    let mut nodes = vec![Node2::Style(Directive::Color(Color::from_hex(0x808080))), Node2::Style(Directive::Opacity(0.45)), Node2::Style(Directive::Thickness(Size::Points(0.75)))];
    nodes.extend(rings.iter().map(|r| Node2::Circle(Round { center: [0.0; 2], radii: [*r; 2], arc: None })));
    let out = |degrees: i64, r: f64| {
        let (sin, cos) = (degrees as f64).to_radians().sin_cos();
        [r * cos, r * sin]
    };
    nodes.extend((0..12).map(|k| Node2::Line(vec![[0.0; 2], out(30 * k, edge)])));
    nodes.push(Node2::Style(Directive::Opacity(0.9)));
    nodes.push(Node2::Style(Directive::FontSize(10.0)));
    nodes.extend((0..12).map(|k| Node2::Text(Label { content: Expr::string(&format!("{}°", 30 * k)), at: out(30 * k, 1.07 * edge), anchor: [0.0; 2] })));
    nodes.extend(rings.iter().map(|r| Node2::Text(Label { content: Expr::string(&format!("{}", (r * 1e6).round() / 1e6)), at: out(75, *r), anchor: [0.0; 2] })));
    Node2::Group(nodes)
}

/// A condition on one variable, taken apart into comparisons, so that where a comparison turns is known exactly.
enum Condition {
    Known(bool),
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    /// How the difference with this number compares to 0.
    Compare(usize, fn(f64) -> bool),
    /// Any other condition: whether the value with this number is not 0.
    Other(usize),
}

impl Condition {
    fn read(e: &Expr, x: SymId, values: &mut Vec<NumProg>) -> Result<Condition> {
        let mut value = |e: Expr| {
            values.push(NumProg::compile(&[e], &[x])?);
            Ok::<usize, MathsError>(values.len() - 1)
        };
        if let Expr::Bool(b) = e {
            return Ok(Condition::Known(*b));
        }
        let test: Option<fn(f64) -> bool> = match e.as_call() {
            Some(("Less", _)) => Some(|d| d < 0.0),
            Some(("LessEqual", _)) => Some(|d| d <= 0.0),
            Some(("Greater", _)) => Some(|d| d > 0.0),
            Some(("GreaterEqual", _)) => Some(|d| d >= 0.0),
            Some(("Equal", _)) => Some(|d| d == 0.0),
            Some(("Unequal", _)) => Some(|d| d != 0.0),
            _ => None,
        };
        Ok(match (e.as_call(), test) {
            (Some((_, args)), Some(test)) => {
                Condition::All(args.windows(2).map(|w| Ok(Condition::Compare(value(minus(w[0].clone(), w[1].clone())?)?, test))).collect::<Result<_>>()?)
            }
            (Some(("And", args)), _) => Condition::All(args.iter().map(|a| Condition::read(a, x, values)).collect::<Result<_>>()?),
            (Some(("Or", args)), _) => Condition::Any(args.iter().map(|a| Condition::read(a, x, values)).collect::<Result<_>>()?),
            (Some(("Not", [a])), _) => Condition::Not(Condition::read(a, x, values)?.into()),
            _ => Condition::Other(value(e.clone())?),
        })
    }

    fn holds(&self, value: &dyn Fn(usize) -> f64) -> bool {
        match self {
            Condition::Known(b) => *b,
            Condition::All(all) => all.iter().all(|c| c.holds(value)),
            Condition::Any(any) => any.iter().any(|c| c.holds(value)),
            Condition::Not(c) => !c.holds(value),
            Condition::Compare(i, test) => test(value(*i)),
            Condition::Other(i) => value(*i) != 0.0 && !value(*i).is_nan(),
        }
    }
}

/// The numbers between `lo` and `hi` that satisfy a condition: intervals with whether each end belongs to them.
fn solutions(e: &Expr, x: SymId, [lo, hi]: [f64; 2]) -> Result<Vec<[(f64, bool); 2]>> {
    let mut values = Vec::new();
    let condition = Condition::read(e, x, &mut values)?;
    // Where the condition can turn, and which differences are 0 there.
    let mut turns: Vec<(f64, Vec<usize>)> = Vec::new();
    const LOOK: usize = 1000;
    let xs: Vec<f64> = (0..=LOOK).map(|i| if i == LOOK { hi } else { lo + (hi - lo) * i as f64 / LOOK as f64 }).collect();
    for (i, f) in values.iter().enumerate() {
        let mut key = |x: f64| {
            let y = f.eval::<f64>(&[x]);
            if y == 0.0 { 0.0 } else { y.signum() }
        };
        for w in xs.windows(2) {
            let (a, b) = (key(w[0]), key(w[1]));
            if a == 0.0 && b == 0.0 || a == b {
                continue;
            }
            let at = if a == 0.0 { w[0] } else if b == 0.0 { w[1] } else {
                let (p, q) = bisect(w[0], w[1], &mut key);
                rounder(p, q)
            };
            // A pole turns the sign too, but the difference is not 0 there.
            let zero = f.eval::<f64>(&[at]).abs() <= 1e-6 * f.eval::<f64>(&[w[0]]).abs().max(f.eval::<f64>(&[w[1]]).abs());
            match turns.iter_mut().find(|t| t.0 == at) {
                Some(t) => t.1.extend(zero.then_some(i)),
                None => turns.push((at, zero.then_some(i).into_iter().collect())),
            }
        }
    }
    turns.sort_by(|a, b| a.0.total_cmp(&b.0));
    let holds = |x: f64, zeros: &[usize]| condition.holds(&|i| if zeros.contains(&i) { 0.0 } else { values[i].eval::<f64>(&[x]) });
    let mut out: Vec<[(f64, bool); 2]> = Vec::new();
    let mut from = (lo, holds(lo, &[]));
    for k in 0..=turns.len() {
        let (to, own) = turns.get(k).map_or_else(|| (hi, holds(hi, &[])), |t| (t.0, holds(t.0, &t.1)));
        if to > from.0 && holds(from.0 + 0.5 * (to - from.0), &[]) {
            match out.last_mut() {
                // One interval where the condition holds also at the turn.
                Some(last) if last[1] == from && from.1 => last[1] = (to, own),
                _ => out.push([from, (to, own)]),
            }
        } else if own && k < turns.len() {
            out.push([(to, true); 2]);
        }
        from = (to, own);
    }
    Ok(out)
}

fn number_line_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let has_range = specs.first().is_some_and(Expr::is_list);
    let mut options = Options::new("NumberLinePlot", &specs[usize::from(has_range)..])?;
    let styles = options.styles("PlotStyle")?;
    // A list of numbers is one set; a list of conditions or of lists is several.
    let sets = match e.items() {
        Some(items) if items.iter().any(|i| to_real(i).is_none()) => items.into_owned(),
        _ => vec![e.clone()],
    };
    let numbers = |set: &Expr| each(set).iter().map(to_real).collect::<Option<Vec<f64>>>();
    let (x, [lo, hi]) = if has_range {
        let ([x], _) = ranges::<1>("NumberLinePlot", specs)?;
        (Some(x.x), [x.lo, x.hi])
    } else {
        let all = sets.iter().filter_map(numbers).flatten().filter(|x| x.is_finite());
        let [a, b] = all.fold([f64::INFINITY, f64::NEG_INFINITY], |[a, b], x| [a.min(x), b.max(x)]);
        if a > b {
            return wrong("number_line_plot(|x| condition, from..to) or number_line_plot([x1, x2, ...])");
        }
        (None, super::padded([a, b], AxisScale::Linear))
    };

    let gray = |width| [Node2::Style(Directive::Color(Color::from_hex(0x808080))), Node2::Style(Directive::Thickness(Size::Points(width)))];
    let mut line = Vec::from(gray(1.25));
    line.push(Node2::Line(vec![[lo, 0.0], [hi, 0.0]]));
    for at in AxisScale::Linear.ticks(lo, hi, 8) {
        line.push(Node2::Line(vec![[at, -0.07], [at, 0.07]]));
        line.push(Node2::Text(Label { content: Expr::string(&at.to_string()), at: [at, -0.14], anchor: [0.0, 1.0] }));
    }
    let mut nodes = vec![Node2::Group(line)];
    for (i, set) in sets.iter().enumerate() {
        let height = 0.5 * (i + 1) as f64;
        let mut run = CurveRun::default();
        if let Some(points) = numbers(set) {
            run.gaps = points.into_iter().map(|x| Gap::Filled { at: [x, height] }).collect();
        } else {
            let Some(x) = x else { return wrong(format!("the condition `{set}` takes a range `from..to`")) };
            env.charge(1000)?;
            for ends in solutions(set, x, [lo, hi])? {
                if ends[0].0 < ends[1].0 {
                    run.segs.push(Seg { points: ends.iter().map(|e| [e.0, height]).collect() });
                }
                // The ends of the picture are no ends of the set.
                for (at, own) in ends.iter().take(if ends[0] == ends[1] { 1 } else { 2 }).filter(|e| e.0 > lo && e.0 < hi) {
                    run.gaps.push(if *own { Gap::Filled { at: [*at, height] } } else { Gap::Hole { at: [*at, height] } });
                }
            }
        }
        let style = styled(i, &[Directive::Thickness(Size::Points(3.0))], &styles);
        nodes.push(Node2::Group(style.into_iter().map(Node2::Style).chain([Node2::Curve(run)]).collect()));
    }
    let mut frame = Frame2 { aspect: Aspect::Ratio(0.08 + 0.05 * sets.len() as f64), ..Default::default() };
    frame.x.range = Some(super::padded([lo, hi], AxisScale::Linear));
    frame.y.range = Some([-0.45, 0.5 * sets.len() as f64 + 0.25]);
    options.frame2(&mut frame)?;
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}
