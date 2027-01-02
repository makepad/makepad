//! Fields over a rectangle: colours for numbers, contours, regions, complex functions, vectors and streamlines, and arrays.
//!
//! Contours come from marching squares, where only the way around a cell matters: a contour leaves a cell where that way
//! passes from inside to outside and enters where it passes back. [`ways_through`] pairs the two, for the squares here and for
//! the faces of the cubes of `plots_3d`. The crossings are then found on the function itself, not on a line between samples, so
//! they lie on the contour to the last digits, and a pole is told from a zero.

use crate::syntax::names;
use super::expr::{self, wrong};
use super::plots::{data_plots, each, held_plots, ranges, robust_range, styled, Options, Range, Sampler};
use super::{Aspect, Color, ColorMap, Directive, Frame2, Graphic, Graphic2D, Label, Node2, Point2, Raster, RgbaRaster, Size};
use crate::error::Result;
use crate::expr::numeric::{to_complex, to_real};
use crate::expr::{Env, Expr, Registry};
use crate::num::Cx;
use std::collections::HashMap;

pub(super) fn register(r: &mut Registry) {
    held_plots! { r,
        "DensityPlot" => density_plot, "density_plot(|x, y| f, a..b, c..d): the values of f as colours";
        "ContourPlot" => contour_plot, "contour_plot(|x, y| f, a..b, c..d): lines of equal value; contour_plot(|x, y| f == g, ...): where f equals g";
        "RegionPlot" => region_plot, "region_plot(|x, y| condition, a..b, c..d): where the condition holds";
        "ComplexPlot" => complex_plot, "complex_plot(|z| f, (-2 - 2*i)..(2 + 2*i)): the angle of f as hue, with dark zeros, white poles and a ring at each power of 2; mesh: \"none\" leaves out the lines";
        "VectorPlot" => vector_plot, "vector_plot(|x, y| [fx, fy], a..b, c..d): arrows along a field";
        "StreamPlot" => stream_plot, "stream_plot(|x, y| [fx, fy], a..b, c..d): the lines that follow a field";
    }
    data_plots! { r,
        "ArrayPlot" => |env, e, rest| array_plot(env, "ArrayPlot", e, rest), "array_plot([[a, b, ...], ...]): numbers as cells, the first row on top";
        "MatrixPlot" => |env, e, rest| array_plot(env, "MatrixPlot", e, rest), "matrix_plot(m): a matrix as cells, with the signs apart";
    }
}

/// Points over a rectangle, `cells` steps apart, in rows from the bottom.
#[derive(Clone, Debug)]
pub struct Grid {
    pub x: [f64; 2],
    pub y: [f64; 2],
    pub cells: [usize; 2],
    /// Whether a ring of points around the others repeats those at the border.
    ring: bool,
}

impl Grid {
    pub fn new(x: [f64; 2], y: [f64; 2], cells: [usize; 2]) -> Grid {
        Grid { x, y, cells, ring: false }
    }

    /// Points in a row.
    pub fn columns(&self) -> usize {
        self.cells[0] + 1 + 2 * usize::from(self.ring)
    }

    pub fn rows(&self) -> usize {
        self.cells[1] + 1 + 2 * usize::from(self.ring)
    }

    pub fn point(&self, i: usize, j: usize) -> Point2 {
        let at = |[lo, hi]: [f64; 2], i: usize, n: usize| {
            let i = i.saturating_sub(usize::from(self.ring)).min(n);
            if i == n { hi } else { lo + (hi - lo) * i as f64 / n as f64 }
        };
        [at(self.x, i, self.cells[0]), at(self.y, j, self.cells[1])]
    }

    pub fn sample(&self, f: &mut dyn FnMut(Point2) -> f64) -> Vec<f64> {
        (0..self.rows()).flat_map(|j| (0..self.columns()).map(move |i| (i, j))).map(|(i, j)| f(self.point(i, j))).collect()
    }

    /// The same points with `outside` all around them.
    fn ringed(&self, values: &[f64], outside: f64) -> (Grid, Vec<f64>) {
        let grid = Grid { ring: true, ..self.clone() };
        let (w, h) = (grid.columns(), grid.rows());
        let mut all = vec![outside; w * h];
        for (j, row) in values.chunks_exact(self.columns()).enumerate() {
            let at = (j + 1) * w + 1;
            all[at..at + row.len()].copy_from_slice(row);
        }
        (grid, all)
    }
}

/// The ways of a contour through a square whose corners, in order around it, are inside or not. Side `k` lies between corners
/// `k` and `k + 1`; each way goes from one side to another with the inside on its left when the corners go counterclockwise.
/// `middle` tells whether the middle is inside, and is asked only where opposite corners are and the others are not.
pub(super) fn ways_through(inside: [bool; 4], middle: &mut dyn FnMut() -> bool) -> impl Iterator<Item = [usize; 2]> {
    let leaves = |k: usize| inside[k] && !inside[(k + 1) % 4];
    let enters = |k: usize| !inside[k] && inside[(k + 1) % 4];
    let saddle = inside[0] == inside[2] && inside[1] == inside[3] && inside[0] != inside[1];
    // Joined corners inside leave the outer ones cut off: the way out turns around the next corner, else around the last.
    let step = if saddle && middle() { 1 } else { 3 };
    let mut ways = [None; 2];
    let found = (0..4).filter(|k| leaves(*k)).filter_map(|k| {
        let mut to = (k + step) % 4;
        while !enters(to) {
            to = (to + step) % 4;
        }
        Some([k, to])
    });
    ways.iter_mut().zip(found).for_each(|(w, f)| *w = Some(f));
    ways.into_iter().flatten()
}

/// Where a function passes 0 on the way from 0 to 1, given its values of different signs there. `None` where it has none or
/// passes through a pole; a step counts.
pub(super) fn crossing(f: &mut dyn FnMut(f64) -> f64, at0: f64, at1: f64) -> Option<f64> {
    let (mut a, mut b, mut fa, mut fb) = (0.0, 1.0, at0, at1);
    if fa == 0.0 || fb == 0.0 {
        return Some(if fa == 0.0 { a } else { b });
    }
    let size = at0.abs().max(at1.abs());
    for turn in 0..200 {
        // The line between the ends, and every third time the middle: neither end stays for long.
        let t = if turn % 3 == 2 { 0.5 * (a + b) } else { a + (b - a) * (fa / (fa - fb)) };
        let y = f(t);
        if !y.is_finite() {
            return None;
        }
        if y.abs() <= 1e-14 * size {
            return Some(t);
        }
        if (y > 0.0) == (fa > 0.0) { (a, fa) = (t, y) } else { (b, fb) = (t, y) }
        if b - a < 1e-13 {
            break;
        }
    }
    // The ends have all but met: beside a pole both values are huge now.
    (fa.abs().min(fb.abs()) <= size).then_some(0.5 * (a + b))
}

/// Joins the pieces `[from, to]` into lines, each in the direction of its first piece. A closed line ends where it starts.
pub(super) fn stitch(pieces: &[[u32; 2]]) -> Vec<Vec<u32>> {
    let mut at: HashMap<u32, Vec<u32>> = HashMap::with_capacity(pieces.len());
    for (i, piece) in pieces.iter().enumerate() {
        piece.iter().for_each(|p| at.entry(*p).or_default().push(i as u32));
    }
    let mut used = vec![false; pieces.len()];
    let mut out = Vec::new();
    // Open lines first, from their ends; what is left is closed.
    for stage in 0..3 {
        for i in 0..pieces.len() {
            let [mut from, mut to] = pieces[i];
            let alone = |p: u32| at[&p].len() % 2 == 1;
            if used[i] || stage == 0 && !alone(from) || stage == 1 && !alone(to) {
                continue;
            }
            if stage == 1 {
                (from, to) = (to, from);
            }
            used[i] = true;
            let mut line = vec![from, to];
            while let Some(next) = at[&to].iter().find(|n| !used[**n as usize]) {
                used[*next as usize] = true;
                let [p, q] = pieces[*next as usize];
                to = if p == to { q } else { p };
                line.push(to);
            }
            out.push(line);
        }
    }
    out
}

/// The lines where `f` is `level`, by marching squares over its values on the grid, with the larger values on their left.
/// Closed ones end at their first point.
pub fn contours(f: &mut dyn FnMut(Point2) -> f64, grid: &Grid, values: &[f64], level: f64) -> Vec<Vec<Point2>> {
    let (w, h) = (grid.columns(), grid.rows());
    let value = |i: usize, j: usize| values[j * w + i] - level;
    // The point where the contour crosses each side, named by the side's first corner and direction.
    let mut crossed: HashMap<u32, Option<Point2>> = HashMap::new();
    let mut pieces = Vec::new();
    for j in 0..h - 1 {
        for i in 0..w - 1 {
            let corners = [(i, j), (i + 1, j), (i + 1, j + 1), (i, j + 1)];
            let v = corners.map(|(i, j)| value(i, j));
            if v.iter().any(|v| !v.is_finite()) || v.iter().all(|v| *v >= 0.0) || v.iter().all(|v| *v < 0.0) {
                continue;
            }
            let mut middle = || {
                let (a, b) = (grid.point(i, j), grid.point(i + 1, j + 1));
                f([0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])]) >= level
            };
            for way in ways_through(v.map(|v| v >= 0.0), &mut middle).collect::<Vec<_>>() {
                let ends = way.map(|side| {
                    // Both cells beside a side see it from the same end.
                    let (p, q) = (corners[side].min(corners[(side + 1) % 4]), corners[side].max(corners[(side + 1) % 4]));
                    let id = ((p.1 * w + p.0) * 2 + usize::from(p.0 == q.0)) as u32;
                    let found = *crossed.entry(id).or_insert_with(|| {
                        let (a, b) = (grid.point(p.0, p.1), grid.point(q.0, q.1));
                        if a == b {
                            return Some(a);
                        }
                        let along = |t: f64| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
                        crossing(&mut |t| f(along(t)) - level, value(p.0, p.1), value(q.0, q.1)).map(along)
                    });
                    found.map(|_| id)
                });
                if let [Some(from), Some(to)] = ends {
                    pieces.push([from, to]);
                }
            }
        }
    }
    let lines = stitch(&pieces).into_iter().map(|line| {
        let mut points: Vec<Point2> = line.iter().filter_map(|id| crossed[id]).collect();
        points.dedup();
        points
    });
    lines.filter(|l| l.len() > 1).collect()
}

/// Twice the area inside a closed line, negative when it goes clockwise.
fn turn(line: &[Point2]) -> f64 {
    line.windows(2).map(|w| w[0][0] * w[1][1] - w[1][0] * w[0][1]).sum()
}

/// Closed lines with the inside on their left as polygons, each hole joined to the outline around it by a cut.
fn polygons(lines: Vec<Vec<Point2>>) -> Vec<Vec<Point2>> {
    let (outer, mut holes): (Vec<_>, Vec<_>) = lines.into_iter().partition(|l| turn(l) > 0.0);
    let mut outer: Vec<(f64, Vec<Point2>)> = outer.into_iter().map(|mut l| {
        let size = turn(&l);
        l.pop();
        (size, l)
    }).collect();
    let right = |l: &[Point2]| (0..l.len()).max_by(|a, b| l[*a][0].total_cmp(&l[*b][0])).unwrap_or(0);
    // From the right: a cut to the right then meets the outline or a hole that is part of it already.
    holes.sort_by(|a, b| b[right(b)][0].total_cmp(&a[right(a)][0]));
    for mut hole in holes {
        hole.pop();
        let start = right(&hole);
        let Some(&from) = hole.get(start) else { continue };
        // The nearest side to the right, of the smallest outline that has one on an odd number of crossings.
        let hits = |l: &[Point2]| -> Vec<(f64, usize)> {
            (0..l.len()).filter_map(|i| {
                let (a, b) = (l[i], l[(i + 1) % l.len()]);
                if (a[1] > from[1]) == (b[1] > from[1]) {
                    return None;
                }
                let x = a[0] + (b[0] - a[0]) * (from[1] - a[1]) / (b[1] - a[1]);
                (x >= from[0]).then_some((x, i))
            }).collect()
        };
        let around = outer.iter_mut().filter(|o| hits(&o.1).len() % 2 == 1).min_by(|a, b| a.0.total_cmp(&b.0));
        let Some((_, outline)) = around else { continue };
        let Some((x, side)) = hits(outline).into_iter().min_by(|a, b| a.0.total_cmp(&b.0)) else { continue };
        let cut = [x, from[1]];
        let way = [cut].into_iter().chain(hole[start..].iter().copied()).chain(hole[..=start].iter().copied()).chain([cut]);
        outline.splice(side + 1..side + 1, way.collect::<Vec<_>>());
    }
    outer.into_iter().map(|o| straightened(o.1)).collect()
}

/// A polygon without the points that lie on a straight line between their neighbours.
fn straightened(l: Vec<Point2>) -> Vec<Point2> {
    let mut out: Vec<Point2> = Vec::with_capacity(l.len());
    for p in l {
        if let [.., a, b] = out[..] {
            let on = |k: usize| a[k] == b[k] && b[k] == p[k];
            let forward = (b[0] - a[0]) * (p[0] - b[0]) + (b[1] - a[1]) * (p[1] - b[1]) > 0.0;
            if forward && (on(0) || on(1)) {
                out.pop();
            }
        }
        out.push(p);
    }
    out
}

/// The frame around a field: square, with its ticks outside.
fn field_frame([x, y]: &[Range; 2]) -> Frame2 {
    let mut frame = Frame2 { frame: true, aspect: Aspect::Ratio(1.0), ..Default::default() };
    frame.x.range = Some([x.lo, x.hi]);
    frame.y.range = Some([y.lo, y.hi]);
    frame
}

fn compile<'e>(env: &'e mut Env, exprs: &[Expr], [x, y]: &[Range; 2]) -> Result<Sampler<'e>> {
    // Off the middle, where a function often has its pole.
    let inside = |r: &Range| r.lo + 0.382 * (r.hi - r.lo);
    Sampler::new(env, exprs, &[x.x, y.x], &[inside(x), inside(y)])
}

/// The third range of `{range: [x, y, values]}` is that of the values.
fn value_range(options: &mut Options) -> Result<Option<[f64; 2]>> {
    let Some(e) = options.take("PlotRange") else { return Ok(None) };
    match e.items().as_deref() {
        Some([_, _, values]) if values.is_list() => expr::point(values).map(Some),
        Some([_, _, _]) => Ok(None),
        _ if e.is_sym("All") => Ok(None),
        _ => expr::point(&e).map(Some),
    }
}

/// Values at the middles of cells.
fn raster(f: &mut Sampler, [x, y]: &[Range; 2], cells: [usize; 2], range: Option<[f64; 2]>, colors: ColorMap) -> Option<Raster> {
    let half = |r: &Range, n: usize| 0.5 * (r.hi - r.lo) / n as f64;
    let (dx, dy) = (half(x, cells[0]), half(y, cells[1]));
    let middles = Grid::new([x.lo + dx, x.hi - dx], [y.lo + dy, y.hi - dy], [cells[0].max(2) - 1, cells[1].max(2) - 1]);
    let values = middles.sample(&mut |p| f.value(&p));
    let range = range.or_else(|| robust_range(values.iter().copied()))?;
    Some(Raster { columns: middles.columns(), values: values.into(), min: [x.lo, y.lo], max: [x.hi, y.hi], range, colors })
}

fn nothing_to_show<T>(e: &Expr) -> Result<T> {
    wrong(format!("`{e}` has no real value in this range"))
}

fn density_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let (at, rest) = ranges::<2>("DensityPlot", specs)?;
    let mut options = Options::new("DensityPlot", rest)?;
    let cells = options.counts("PlotPoints", 96, 2)?;
    let colors = options.color_map(env, ColorMap::Viridis)?;
    let range = value_range(&mut options)?;
    let mut frame = field_frame(&at);
    options.frame2(&mut frame)?;
    let mut f = compile(env, std::slice::from_ref(e), &at)?;
    let raster = raster(&mut f, &at, cells, range, colors);
    f.finish()?;
    let Some(raster) = raster else { return nothing_to_show(e) };
    Ok(Graphic::D2(Graphic2D { nodes: vec![Node2::Raster(raster)], frame }))
}

/// The heights of contours: those given, `n` of them evenly spaced, or about ten round ones.
pub(super) fn levels(given: Option<Expr>, [lo, hi]: [f64; 2]) -> Result<Vec<f64>> {
    let between = |n: usize| (1..=n).map(|k| lo + (hi - lo) * k as f64 / (n + 1) as f64).collect();
    let Some(e) = given else {
        let round: Vec<f64> = super::AxisScale::Linear.ticks(lo, hi, 10).into_iter().filter(|l| *l > lo && *l < hi).collect();
        return Ok(if round.is_empty() { between(1) } else { round });
    };
    if let Some(items) = e.items() {
        return items.iter().map(expr::number).collect();
    }
    match e.as_i64().and_then(|n| usize::try_from(n).ok()) {
        Some(n) => Ok(between(n)),
        None => wrong(format!("Contours is a number of contours or a list of values, not `{e}`")),
    }
}

fn contour_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let (at, rest) = ranges::<2>("ContourPlot", specs)?;
    let mut options = Options::new("ContourPlot", rest)?;
    let cells = options.counts::<2>("PlotPoints", 96, 2)?;
    let grid = Grid::new([at[0].lo, at[0].hi], [at[1].lo, at[1].hi], cells);
    let colors = options.color_map(env, ColorMap::Viridis)?;
    let styles = options.styles("ContourStyle")?;
    let shading = options.flag("ContourShading", true)?;
    let labels = options.flag("ContourLabels", false)?;
    let given = options.take("Contours");
    let range = value_range(&mut options)?;
    let mut frame = field_frame(&at);
    options.frame2(&mut frame)?;
    let thick = |width| Directive::Thickness(Size::Points(width));

    let parts = each(e);
    let equation = |e: &Expr| match e.args_of("Equal") {
        Some([a, b]) => Some((a.clone(), b.clone())),
        _ => None,
    };
    if parts.iter().any(|p| equation(p).is_some()) {
        let mut nodes = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let Some((a, b)) = equation(part) else { return wrong(format!("`{part}` is no equation")) };
            let mut f = compile(env, &[crate::expr::arith::minus(a, b)?], &at)?;
            let values = grid.sample(&mut |p| f.value(&p));
            let lines = contours(&mut |p| f.value(&p), &grid, &values, 0.0);
            f.finish()?;
            let style = styled(i, &[thick(2.0)], &styles);
            nodes.push(Node2::Group(style.into_iter().map(Node2::Style).chain(lines.into_iter().map(Node2::Line)).collect()));
        }
        return Ok(Graphic::D2(Graphic2D { nodes, frame }));
    }
    if matches!(e, Expr::Bool(_)) {
        return wrong(format!("the equation is {e} everywhere"));
    }

    let mut f = compile(env, std::slice::from_ref(e), &at)?;
    let mut nodes = Vec::new();
    let values = grid.sample(&mut |p| f.value(&p));
    let Some([lo, hi]) = range.or_else(|| robust_range(values.iter().copied())) else {
        f.finish()?;
        return nothing_to_show(e);
    };
    if shading {
        nodes.extend(raster(&mut f, &at, cells, Some([lo, hi]), colors.clone()).map(Node2::Raster));
    }
    for (i, level) in levels(given, [lo, hi])?.into_iter().enumerate() {
        let lines = contours(&mut |p| f.value(&p), &grid, &values, level);
        if lines.is_empty() {
            continue;
        }
        // Over the shading a quiet dark line, else the level's own colour.
        let mut style = if shading {
            vec![Directive::Color(Color::rgb(0.0, 0.0, 0.0).with_alpha(0.55)), thick(1.0)]
        } else {
            vec![Directive::Color(colors.at((level - lo) / (hi - lo))), thick(1.8)]
        };
        if !styles.is_empty() {
            style.extend_from_slice(&styles[i % styles.len()]);
        }
        let text = labels.then(|| lines.iter().max_by_key(|l| l.len())).flatten().map(|l| {
            let written = Expr::string(&format!("{}", (level * 1e6).round() / 1e6));
            Node2::Group(vec![Node2::Style(Directive::FontSize(10.0)), Node2::Text(Label { content: written, at: l[l.len() / 2], anchor: [0.0; 2] })])
        });
        nodes.push(Node2::Group(style.into_iter().map(Node2::Style).chain(lines.into_iter().map(Node2::Line)).chain(text).collect()));
    }
    f.finish()?;
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

fn region_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let (at, rest) = ranges::<2>("RegionPlot", specs)?;
    let mut options = Options::new("RegionPlot", rest)?;
    let grid = Grid::new([at[0].lo, at[0].hi], [at[1].lo, at[1].hi], options.counts("PlotPoints", 96, 2)?);
    let styles = options.styles("PlotStyle")?;
    let boundary = options.take("BoundaryStyle").filter(|e| !e.is_sym("None")).map(|e| expr::style(&e)).transpose()?;
    let mut frame = field_frame(&at);
    options.frame2(&mut frame)?;
    let mut nodes = Vec::new();
    for (i, condition) in each(e).iter().enumerate() {
        let known = |b: bool| Expr::int(b.into());
        let as_number = match condition {
            Expr::Bool(b) => known(*b),
            c => Expr::call("If", [c.clone(), known(true), known(false)]),
        };
        let mut f = compile(env, &[as_number], &at)?;
        let mut inside = |p: Point2| if f.value(&p) == 1.0 { 1.0 } else { -1.0 };
        let values = grid.sample(&mut inside);
        let edges = contours(&mut inside, &grid, &values, 0.0);
        let (ring, ringed) = grid.ringed(&values, -1.0);
        let areas = polygons(contours(&mut inside, &ring, &ringed, 0.0));
        f.finish()?;
        let mut fill = styled(i, &[], &styles);
        fill.push(Directive::Opacity(0.3));
        nodes.push(Node2::Group(fill.into_iter().map(Node2::Style).chain(areas.into_iter().map(Node2::Polygon)).collect()));
        let mut line = styled(i, &[Directive::Thickness(Size::Points(1.8))], &styles);
        line.extend(boundary.iter().flatten().cloned());
        nodes.push(Node2::Group(line.into_iter().map(Node2::Style).chain(edges.into_iter().map(Node2::Line)).collect()));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// The colour of a complex value: its angle as the hue (red for positive numbers), a dark eye at 0 and a white glow towards
/// infinity. The light climbs from each power of 2 to the next and drops there, which draws a ring; faint spokes mark the
/// eighths of a turn.
pub fn domain_color(w: Cx) -> Color {
    domain_shade(w, [0.0; 2])
}

/// [`domain_color`] for a sample whose neighbours are `steps` away, in powers of 2 and in turns: rings and spokes too close to
/// each other for the grid fade out instead of making patterns of their own, and zeros and poles stand out.
pub(super) fn domain_shade(w: Cx, steps: [f64; 2]) -> Color {
    let size = w.abs();
    if size.is_nan() {
        return Color::rgb(0.0, 0.0, 0.0).with_alpha(0.0);
    }
    if size.is_infinite() || size == 0.0 {
        let end = if size == 0.0 { 0.0 } else { 1.0 };
        return Color::rgb(end, end, end);
    }
    let seen = |step: f64, closest: f64| (1.0 - step / closest).clamp(0.0, 1.0);
    let turns = w.arg() / std::f64::consts::TAU;
    let climb = size.log2() - size.log2().floor();
    let ring = if climb < 0.94 { climb / 0.94 } else { (1.0 - climb) / 0.06 };
    let from_spoke = (8.0 * turns - (8.0 * turns).round()).abs();
    let spoke = (1.0 - from_spoke / 0.07).max(0.0);
    let light = (1.0 - 0.24 * (0.5 + (0.5 - ring) * seen(steps[0], 0.5))) * (1.0 - 0.16 * spoke * seen(steps[1], 0.06));
    let (black, white) = (Color::rgb(0.0, 0.0, 0.0), Color::rgb(1.0, 1.0, 1.0));
    let shaded = black.mix(Color::of_phase(turns), light);
    // Black and white belong to the zeros and poles themselves, where the size changes from sample to sample: a wide region of
    // small or large values keeps its hues.
    let beside = (steps[0] / 0.5).min(1.0);
    let (small, large) = (1.0 / (1.0 + (size / 0.3).powf(1.5)), 1.0 / (1.0 + (10.0 / size).powf(1.5)));
    shaded.mix(black, small * (0.55 + 0.4 * beside)).mix(white, large * (0.35 + 0.6 * beside))
}

/// How far each sample of a grid lies from its neighbours, for [`domain_shade`].
pub(super) fn domain_steps(values: &[Cx], columns: usize) -> Vec<[f64; 2]> {
    let polar: Vec<[f64; 2]> = values.iter().map(|w| [w.abs().log2(), w.arg() / std::f64::consts::TAU]).collect();
    let mut out = vec![[0f64; 2]; values.len()];
    let mut compare = |i: usize, j: usize| {
        let (size, turn) = ((polar[i][0] - polar[j][0]).abs(), (polar[i][1] - polar[j][1]).abs());
        for k in [i, j] {
            // Zeros, poles and gaps have no rings.
            out[k][0] = out[k][0].max(if size.is_nan() { f64::INFINITY } else { size });
            out[k][1] = out[k][1].max(turn.min(1.0 - turn));
        }
    };
    for i in 0..values.len() {
        if (i + 1) % columns != 0 {
            compare(i, i + 1);
        }
        if i + columns < values.len() {
            compare(i, i + columns);
        }
    }
    out
}

/// The powers of 2 whose rings are worth a line among these sizes, as exponents: at most about two dozen.
pub(super) fn ring_levels(sizes: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut all: Vec<f64> = sizes.map(f64::log2).filter(|l| l.is_finite()).collect();
    all.sort_by(f64::total_cmp);
    // The last hundredth at either end is the inside of a zero or a pole.
    let edge = all.len() / 100;
    let (Some(&lo), Some(&hi)) = (all.get(edge), all.iter().rev().nth(edge)) else { return Vec::new() };
    let step = ((hi - lo) / 24.0).ceil().max(1.0);
    let first = (lo / step).ceil();
    (0..25).map(|k| (first + f64::from(k)) * step).take_while(|l| *l <= hi).collect()
}

/// The rings `|w| = 2^k` through samples in rows, between which the logarithm of the size is taken as linear.
fn rings(values: &[Cx], grid: &Grid) -> Vec<Vec<Point2>> {
    let sizes: Vec<f64> = values.iter().map(|w| w.abs().log2()).collect();
    let columns = grid.columns();
    let mut between = |p: Point2| {
        let place = |x: f64, [lo, hi]: [f64; 2], n: usize| {
            let at = ((x - lo) / (hi - lo) * n as f64).clamp(0.0, n as f64);
            let i = (at as usize).min(n - 1);
            (i, at - i as f64)
        };
        let ((i, u), (j, v)) = (place(p[0], grid.x, grid.cells[0]), place(p[1], grid.y, grid.cells[1]));
        let row = |j: usize| sizes[j * columns + i] * (1.0 - u) + sizes[j * columns + i + 1] * u;
        row(j) * (1.0 - v) + row(j + 1) * v
    };
    let cell = [0, 1].map(|k| (if k == 0 { grid.x[1] - grid.x[0] } else { grid.y[1] - grid.y[0] }) / grid.cells[k] as f64);
    // A ring of a few cells would be a knot.
    let is_ring = |l: &Vec<Point2>| (0..2).any(|k| {
        let (lo, hi) = l.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), p| (a.min(p[k]), b.max(p[k])));
        hi - lo > 4.0 * cell[k]
    });
    ring_levels(values.iter().map(|w| w.abs())).into_iter().flat_map(|level| contours(&mut between, grid, &sizes, level)).filter(is_ring).collect()
}

/// `[z, from, to]` with complex corners, or `[z, r]` for a square around 0.
pub(super) fn complex_range(plot: &str, spec: &Expr) -> Result<[Range; 2]> {
    let corners = match spec.args_of("List") {
        Some([Expr::Sym(z), r]) => to_real(r).filter(|r| *r > 0.0).map(|r| (*z, Cx::new(-r, -r), Cx::new(r, r))),
        Some([Expr::Sym(z), a, b]) => to_complex(a).zip(to_complex(b)).map(|(a, b)| (*z, a, b)),
        _ => None,
    };
    match corners {
        Some((z, a, b)) if a.re < b.re && a.im < b.im => {
            Ok([Range { x: z, lo: a.re, hi: b.re, unit: None }, Range { x: z, lo: a.im, hi: b.im, unit: None }])
        }
        _ => wrong(format!("{} takes a range from the lower left corner to the upper right one, not `{spec}`", names::of_head(plot))),
    }
}

/// A complex function over the rectangle of `complex_range`.
pub(super) fn complex_function<'e>(env: &'e mut Env, e: &Expr, [x, _]: &[Range; 2]) -> Result<Sampler<'e>> {
    Sampler::new(env, std::slice::from_ref(e), &[x.x], &[x.lo + 0.382 * (x.hi - x.lo)])
}

fn complex_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let Some((spec, rest)) = specs.split_first() else { return wrong("complex_plot(|z| f, from..to)") };
    let at = complex_range("ComplexPlot", spec)?;
    let mut options = Options::new("ComplexPlot", rest)?;
    let [columns, rows] = options.counts("PlotPoints", 200, 2)?;
    // A map colours the angle; without one the colours show the size too.
    let map = match options.take("ColorFunction") {
        Some(e) => Some(ColorMap::from_expr(&e).map_or_else(|| wrong(format!("`{e}` is no colour map")), Ok)?),
        None => None,
    };
    let lined = options.flag("Mesh", true)?;
    let mut frame = field_frame(&at);
    frame.aspect = Aspect::Equal;
    options.frame2(&mut frame)?;
    let [x, y] = &at;
    let mut f = complex_function(env, e, &at)?;
    let half = |r: &Range, n: usize| 0.5 * (r.hi - r.lo) / n as f64;
    let (dx, dy) = (half(x, columns), half(y, rows));
    let middles = Grid::new([x.lo + dx, x.hi - dx], [y.lo + dy, y.hi - dy], [columns - 1, rows - 1]);
    let places = (0..rows).flat_map(|j| (0..columns).map(move |i| (i, j)));
    let values: Vec<Cx> = places.map(|(i, j)| middles.point(i, j)).map(|p| f.complex(Cx::new(p[0], p[1]))).collect();
    f.finish()?;
    let color = |(w, steps): (&Cx, [f64; 2])| match &map {
        Some(map) if w.is_finite() => map.at(w.arg() / std::f64::consts::TAU + 0.5),
        _ => domain_shade(*w, steps),
    };
    let pixels: Vec<u8> = values.iter().zip(domain_steps(&values, columns)).map(color).flat_map(Color::to_bytes).collect();
    if pixels.chunks_exact(4).all(|p| p[3] == 0) {
        return wrong(format!("`{e}` has no value in this range"));
    }
    let image = RgbaRaster { columns, pixels: pixels.into(), min: [x.lo, y.lo], max: [x.hi, y.hi] };
    let mut nodes = vec![Node2::RgbaRaster(image)];
    if lined {
        let style = [Directive::Color(Color::rgb(0.0, 0.0, 0.0).with_alpha(0.4)), Directive::Thickness(Size::Points(0.8))];
        nodes.push(Node2::Group(style.into_iter().map(Node2::Style).chain(rings(&values, &middles).into_iter().map(Node2::Line)).collect()));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// The two components of a plane field.
fn components(plot: &str, e: &Expr) -> Result<Vec<Expr>> {
    match e.items() {
        Some(parts) if parts.len() == 2 => Ok(parts.into_owned()),
        _ => wrong(format!("{} takes a field [fx, fy], not `{e}`", names::of_head(plot))),
    }
}

fn vector_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let (at, rest) = ranges::<2>("VectorPlot", specs)?;
    let mut options = Options::new("VectorPlot", rest)?;
    let [nx, ny] = options.counts("VectorPoints", 16, 2)?;
    let colors = options.color_map(env, ColorMap::Viridis)?;
    let styles = options.styles("VectorStyle")?;
    let mut frame = field_frame(&at);
    let [x, y] = &at;
    let step = [(x.hi - x.lo) / nx as f64, (y.hi - y.lo) / ny as f64];
    options.frame2(&mut frame)?;
    let mut f = compile(env, &components("VectorPlot", e)?, &at)?;
    let mut arrows = Vec::new();
    for j in 0..ny {
        for i in 0..nx {
            let p = [x.lo + (i as f64 + 0.5) * step[0], y.lo + (j as f64 + 0.5) * step[1]];
            let v = f.at::<2>(&p);
            // Its length in cells.
            let size = (v[0] / step[0]).hypot(v[1] / step[1]);
            if size.is_finite() && size > 0.0 {
                arrows.push((p, v, size));
            }
        }
    }
    f.finish()?;
    let Some([_, longest]) = robust_range(arrows.iter().map(|a| a.2)) else { return nothing_to_show(e) };
    let mut nodes = vec![Node2::Style(Directive::Thickness(Size::Points(1.5)))];
    for (p, v, size) in arrows {
        // The longest fills its cell; those beside a pole are cut to that.
        let scale = 0.95 / longest.max(size);
        if styles.is_empty() {
            nodes.push(Node2::Style(Directive::Color(colors.at(size / longest))));
        }
        let half = [0.5 * v[0] * scale, 0.5 * v[1] * scale];
        nodes.push(Node2::Arrow(vec![[p[0] - half[0], p[1] - half[1]], [p[0] + half[0], p[1] + half[1]]]));
    }
    if let Some(style) = styles.first() {
        nodes.splice(1..1, style.iter().cloned().map(Node2::Style));
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// The opacity of a streamline where the field is slowest; it is full where the field is fastest.
const FAINTEST: f64 = 0.35;

/// Streamlines in the unit square, each at least about a cell from the others.
struct Streams<'a> {
    /// The direction of the field, of length 1; `None` where it has none.
    direction: &'a mut dyn FnMut(Point2) -> Option<Point2>,
    cells: usize,
    /// Which line passes through each cell, from 1.
    taken: Vec<u32>,
}

impl Streams<'_> {
    fn cell(&self, p: Point2) -> Option<usize> {
        let at = |x: f64| (0.0..=1.0).contains(&x).then(|| ((x * self.cells as f64) as usize).min(self.cells - 1));
        Some(at(p[1])? * self.cells + at(p[0])?)
    }

    /// One step of the classical Runge-Kutta method.
    fn step(&mut self, p: Point2, h: f64) -> Option<Point2> {
        let to = |d: Point2, h: f64| [p[0] + h * d[0], p[1] + h * d[1]];
        let a = (self.direction)(p)?;
        let b = (self.direction)(to(a, 0.5 * h))?;
        let c = (self.direction)(to(b, 0.5 * h))?;
        let d = (self.direction)(to(c, h))?;
        Some(std::array::from_fn(|i| p[i] + h / 6.0 * (a[i] + 2.0 * b[i] + 2.0 * c[i] + d[i])))
    }

    /// Follows the field from `start`, forwards or backwards, until it leaves the square, rests, or comes to a cell that is
    /// taken. The points after the start, and whether the line closes. `visited` gets the cells passed.
    fn follow(&mut self, start: Point2, sign: f64, visited: &mut Vec<usize>) -> (Vec<Point2>, bool) {
        let cell = 1.0 / self.cells as f64;
        let (longest, shortest, precision) = (0.4 * cell, 1e-3 * cell, 1e-5);
        let (mut h, mut p, mut length) = (0.2 * cell, start, 0.0);
        let mut out = Vec::new();
        let first = self.cell(start);
        let mut current = first;
        while length < 6.0 {
            // One step against two of half its length tells the error.
            let Some(whole) = self.step(p, sign * h) else { break };
            let Some(half) = self.step(p, 0.5 * sign * h) else { break };
            let Some(next) = self.step(half, 0.5 * sign * h) else { break };
            let error = (whole[0] - next[0]).hypot(whole[1] - next[1]);
            if error > precision && h > shortest {
                h = (0.5 * h).max(shortest);
                continue;
            }
            // Turning on the spot: the field points at a place of rest from all sides.
            let moved = (next[0] - p[0]).hypot(next[1] - p[1]);
            if moved < 0.3 * h {
                break;
            }
            let Some(here) = self.cell(next) else {
                // Up to the border.
                let mut inside = 0.0;
                let mut outside = 1.0;
                let at = |t: f64| [p[0] + t * (next[0] - p[0]), p[1] + t * (next[1] - p[1])];
                for _ in 0..40 {
                    let t = 0.5 * (inside + outside);
                    if self.cell(at(t)).is_some() { inside = t } else { outside = t }
                }
                out.push(at(inside));
                break;
            };
            length += moved;
            if length > 3.0 * cell && (next[0] - start[0]).hypot(next[1] - start[1]) < h {
                out.push(start);
                return (out, true);
            }
            if Some(here) != current {
                let own = visited.contains(&here);
                if self.taken[here] != 0 || own && Some(here) != first {
                    break;
                }
                if !own {
                    visited.push(here);
                }
                current = Some(here);
            }
            out.push(next);
            p = next;
            if error < precision / 40.0 {
                h = (2.0 * h).min(longest);
            }
        }
        (out, false)
    }

    fn lines(&mut self) -> Vec<Vec<Point2>> {
        let count = self.cells * self.cells;
        // Starts all over the square in turn: steps of the golden section of the cells, without a common factor.
        let gcd = |mut a: usize, mut b: usize| {
            while b != 0 {
                (a, b) = (b, a % b);
            }
            a
        };
        let stride = ((count as f64 * 0.618) as usize..).find(|s| gcd(*s, count) == 1).unwrap_or(1);
        let mut out = Vec::new();
        for k in 0..count {
            let at = k * stride % count;
            if self.taken[at] != 0 {
                continue;
            }
            let start = [at % self.cells, at / self.cells].map(|i| (i as f64 + 0.5) / self.cells as f64);
            let mut visited = vec![at];
            let (ahead, closed) = self.follow(start, 1.0, &mut visited);
            let mut line: Vec<Point2> = if closed { Vec::new() } else { self.follow(start, -1.0, &mut visited).0 };
            line.reverse();
            line.push(start);
            line.extend(ahead);
            // A stub between two others only fills a gap that is no gap.
            if length(&line) < 1.6 / self.cells as f64 {
                continue;
            }
            out.push(line);
            visited.into_iter().for_each(|c| self.taken[c] = out.len() as u32);
        }
        out
    }
}

/// Whether the field rests or has a pole within each of `cells` by `cells` cells: its direction turns by a whole turn on the
/// way around one.
fn critical_cells(direction: &mut dyn FnMut(Point2) -> Option<Point2>, cells: usize) -> Vec<bool> {
    let w = cells + 1;
    // Beside the corners themselves, where symmetric fields have their places of rest.
    let place = |i: usize| ((i as f64 + 0.013) / cells as f64).min(1.0);
    let corners: Vec<Option<f64>> = (0..w * w).map(|k| direction([place(k % w), place(k / w)]).map(|d| d[1].atan2(d[0]))).collect();
    (0..cells * cells).map(|k| {
        let at = k / cells * w + k % cells;
        let Some(angles) = [at, at + 1, at + w + 1, at + w].iter().map(|i| corners[*i]).collect::<Option<Vec<f64>>>() else { return true };
        let turn = |k: usize| (angles[(k + 1) % 4] - angles[k] + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU) - std::f64::consts::PI;
        (0..4).map(turn).sum::<f64>().abs() > std::f64::consts::PI
    }).collect()
}

/// Streamlines about a cell apart, and half as far around the places where the field rests or has a pole.
fn streamlines(direction: &mut dyn FnMut(Point2) -> Option<Point2>, cells: usize) -> Vec<Vec<Point2>> {
    let mut lines = Streams { direction, cells, taken: vec![0; cells * cells] }.lines();
    let critical = critical_cells(direction, cells);
    // A finer grid, free only near those places and where no line passes yet.
    let fine = 2 * cells;
    let mut taken = vec![1u32; fine * fine];
    for (k, _) in critical.iter().enumerate().filter(|c| *c.1) {
        let near = |i: usize| (2 * i).saturating_sub(3)..(2 * i + 5).min(fine);
        near(k / cells).for_each(|j| taken[j * fine..][near(k % cells)].fill(0));
    }
    if taken.iter().all(|t| *t != 0) {
        return lines;
    }
    for w in lines.iter().flat_map(|l| l.windows(2)) {
        // A step is shorter than a fine cell.
        for t in [0.0, 0.5, 1.0] {
            let at = [0, 1].map(|k| (((w[0][k] + (w[1][k] - w[0][k]) * t) * fine as f64) as usize).min(fine - 1));
            taken[at[1] * fine + at[0]] = 1;
        }
    }
    lines.extend(Streams { direction, cells: fine, taken }.lines());
    lines
}

fn length(line: &[Point2]) -> f64 {
    line.windows(2).map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1])).sum()
}

/// A line cut at lengths along it, in ascending order: one more piece than cuts.
fn cut(line: &[Point2], cuts: &[f64]) -> Vec<Vec<Point2>> {
    let mut out = Vec::new();
    let mut piece = vec![line[0]];
    let (mut done, mut cuts) = (0.0, cuts.iter().peekable());
    for w in line.windows(2) {
        let step = (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]);
        while let Some(at) = cuts.next_if(|c| **c < done + step) {
            let t = ((at - done) / step).clamp(0.0, 1.0);
            let p = [w[0][0] + (w[1][0] - w[0][0]) * t, w[0][1] + (w[1][1] - w[0][1]) * t];
            piece.push(p);
            out.push(std::mem::replace(&mut piece, vec![p]));
        }
        piece.push(w[1]);
        done += step;
    }
    out.push(piece);
    out.iter_mut().for_each(|p| p.dedup());
    out
}

fn stream_plot(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let (at, rest) = ranges::<2>("StreamPlot", specs)?;
    let mut options = Options::new("StreamPlot", rest)?;
    let cells = options.count("StreamPoints", 26, 2)?;
    let colors = options.color_map(env, ColorMap::Viridis)?;
    let styles = options.styles("StreamStyle")?;
    let mut frame = field_frame(&at);
    options.frame2(&mut frame)?;
    let [x, y] = &at;
    let extent = [x.hi - x.lo, y.hi - y.lo];
    let place = |p: &Point2| [x.lo + p[0] * extent[0], y.lo + p[1] * extent[1]];
    let mut f = compile(env, &components("StreamPlot", e)?, &at)?;
    let mut direction = |p: Point2| {
        let v = f.at::<2>(&place(&p));
        let d = [v[0] / extent[0], v[1] / extent[1]];
        let size = d[0].hypot(d[1]);
        (size > 0.0 && size.is_finite()).then(|| [d[0] / size, d[1] / size])
    };
    let lines = streamlines(&mut direction, cells);
    // Heads along each line: one in the middle, or several along a long one. The pieces between them have the colour of the
    // speed halfway.
    let mut pieces = Vec::new();
    for line in &lines {
        let whole = length(line);
        let heads = ((whole / 0.45).round() as usize).max(1);
        let cuts: Vec<f64> = (0..heads).map(|k| whole * (k as f64 + 0.5) / heads as f64).collect();
        let parts = cut(line, &cuts);
        let last = parts.len() - 1;
        for (k, part) in parts.into_iter().enumerate().filter(|p| p.1.len() > 1) {
            let v = f.at::<2>(&place(&part[part.len() / 2]));
            // A short line around a place of rest has no room for a head.
            pieces.push((part, v[0].hypot(v[1]), k < last && whole * cells as f64 > 1.5));
        }
    }
    f.finish()?;
    let Some([slow, fast]) = robust_range(pieces.iter().map(|p| p.1)) else { return nothing_to_show(e) };
    // By the ratio of the speeds: beside a pole a few are far above all others.
    let slow = slow.max(1e-2 * fast);
    let own = |pick: fn(&Directive) -> bool| styles.iter().flatten().any(pick);
    let (colored, faded) = (styles.is_empty(), !own(|d| matches!(d, Directive::Opacity(_))));
    let mut nodes = vec![Node2::Style(Directive::Thickness(Size::Points(1.4)))];
    nodes.extend(styles.first().into_iter().flatten().cloned().map(Node2::Style));
    for (piece, speed, has_head) in pieces {
        let share = if fast > slow { ((speed / slow).ln() / (fast / slow).ln()).clamp(0.0, 1.0) } else { 1.0 };
        if colored {
            nodes.push(Node2::Style(Directive::Color(colors.at(if fast > slow { share } else { 0.5 }))));
        }
        if faded {
            nodes.push(Node2::Style(Directive::Opacity(FAINTEST + (1.0 - FAINTEST) * share)));
        }
        let points = piece.iter().map(place).collect();
        nodes.push(if has_head { Node2::Arrow(points) } else { Node2::Line(points) });
    }
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}

/// Cells with the first row on top.
fn array_plot(env: &mut Env, name: &'static str, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let signed = name == "MatrixPlot";
    let mut options = Options::new(name, rest)?;
    let rules = options.take("ColorRules");
    let white = Color::rgb(1.0, 1.0, 1.0);
    let usual = if signed { [0x14477A, 0x5B9BD5, 0xFFFFFF, 0xF5A34B, 0xA63A0A].map(Color::from_hex).to_vec() } else { vec![white, Color::rgb(0.0, 0.0, 0.0)] };
    let colors = options.color_map(env, ColorMap::Custom(usual))?;
    let mesh = options.flag("Mesh", false)?;
    let range = value_range(&mut options)?;

    let rows = each(e);
    let (height, width) = (rows.len(), rows.first().and_then(Expr::items).map_or(0, |r| r.len()));
    if width == 0 || rows.iter().any(|r| r.items().is_none_or(|r| r.len() != width)) {
        return wrong(format!("{} takes rows of one length", names::of_head(name)));
    }
    env.charge((width * height) as u64)?;
    let max = [width as f64, height as f64];
    let first = rows[0].items().and_then(|r| r.first().cloned());
    let node = if rules.is_some() || first.is_some_and(|c| to_real(&c).is_none() && Color::from_expr(&c).is_some()) {
        let rules = match rules.as_ref().and_then(|r| r.args_of("List")) {
            Some(rules) => rules.iter().map(|r| match r.args_of("Rule") {
                Some([value, color]) => Ok((value.clone(), expr::color(color)?)),
                _ => wrong(format!("`{r}` is no colour rule: write [1, red]")),
            }).collect::<Result<Vec<_>>>()?,
            None if rules.is_some() => return wrong("color_rules is a list of pairs [value, color]"),
            None => Vec::new(),
        };
        let of = |cell: &Expr| {
            // `["other", color]` is for the rest.
            let found = rules.iter().find(|r| r.0 == *cell || matches!(&r.0, Expr::Str(s) if **s == *"other") || r.0.to_f64().is_some_and(|v| Some(v) == cell.to_f64()));
            found.map(|r| r.1).or_else(|| Color::from_expr(cell)).unwrap_or_else(|| to_real(cell).map_or(white.with_alpha(0.0), |v| colors.at(v)))
        };
        let pixels = rows.iter().rev().flat_map(|r| each(r)).flat_map(|cell| of(&cell).to_bytes()).collect();
        Node2::RgbaRaster(RgbaRaster { columns: width, pixels, min: [0.0; 2], max })
    } else {
        // A cell without a number stays clear.
        let mut values = Vec::with_capacity(width * height);
        for row in rows.iter().rev() {
            match row {
                Expr::PackedF64(_, data) => values.extend_from_slice(data),
                _ => values.extend(each(row).iter().map(|c| to_real(c).unwrap_or(f64::NAN))),
            }
        }
        let finite = || values.iter().copied().filter(|v| v.is_finite());
        let (lo, hi) = finite().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| (a.min(v), b.max(v)));
        if lo > hi {
            return wrong(format!("{} takes rows of numbers", names::of_head(name)));
        }
        let size = lo.abs().max(hi.abs());
        let size = if size == 0.0 { 1.0 } else { size };
        // 0 is white in both, unless all numbers are on one side and far from it.
        let range = range.unwrap_or(if signed { [-size, size] } else if lo >= 0.0 { [0.0, size] } else { [lo, hi] });
        Node2::Raster(Raster { columns: width, values: values.into(), min: [0.0; 2], max, range, colors })
    };
    let mut nodes = vec![node];
    if mesh {
        nodes.push(Node2::Style(Directive::Color(Color::from_hex(0x808080))));
        nodes.push(Node2::Style(Directive::Thickness(Size::Points(0.5))));
        nodes.extend((0..=width).map(|i| Node2::Line(vec![[i as f64, 0.0], [i as f64, max[1]]])));
        nodes.extend((0..=height).map(|j| Node2::Line(vec![[0.0, j as f64], [max[0], j as f64]])));
    }
    let mut frame = Frame2 { frame: signed, ..Default::default() };
    frame.x.range = Some([0.0, max[0]]);
    frame.y.range = Some([0.0, max[1]]);
    if signed {
        // The numbers of the columns, and of the rows from the top.
        let marks = |n: usize, at: &dyn Fn(f64) -> f64| {
            let step = super::AxisScale::Linear.ticks(0.0, n as f64, 6);
            let step = if n <= 8 { 1.0 } else { step.get(1).map_or(1.0, |s| s - step[0]).max(1.0) };
            let all = (1..).map(|k| k as f64 * step).take_while(|k| *k <= n as f64);
            let first = (step > 1.0).then_some(1.0);
            Some(first.into_iter().chain(all).map(|k| (at(k), Expr::int(k as i64))).collect())
        };
        frame.x.ticks = marks(width, &|k| k - 0.5);
        frame.y.ticks = marks(height, &|k| max[1] - k + 0.5);
    }
    options.frame2(&mut frame)?;
    Ok(Graphic::D2(Graphic2D { nodes, frame }))
}
