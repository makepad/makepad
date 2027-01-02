//! Surfaces and curves in space: over a rectangle, by parameters, around an axis, as the zeros of a function, from data.
//!
//! Every surface is one [`Mesh3D`] with a normal for each point, taken from the function itself and not from the triangles, a
//! colour for each point, and lines along it. [`implicit`] walks the cubes of a grid without a table of cases: on each face of
//! a cube the surface leaves the lines of marching squares, and the lines of its six faces join into the loops that bound the
//! surface's pieces inside it. Two cubes agree on the face between them, so the surface has no cracks.

use crate::syntax::names;
use super::expr::{self, wrong};
use super::plots::{color_of, data_plots, each, held_plots, ranges, robust_range, Options, Range, Sampler};
use super::plots_2d::{path, vectors};
use super::plots_fields::{complex_function, complex_range, crossing, domain_shade, domain_steps, levels, ring_levels, stitch, ways_through};
use super::{Color, ColorMap, Directive, Frame3, Graphic, Graphic3D, Mesh3D, Node3, Point3, Size};
use crate::error::Result;
use crate::expr::arith::minus;
use crate::expr::numeric::to_real;
use crate::expr::{Env, Expr, Registry};
use crate::num::Cx;
use std::collections::HashMap;

pub(super) fn register(r: &mut Registry) {
    held_plots! { r,
        "Plot3D" => plot_3d, "plot_3d(|x, y| f, a..b, c..d): the surface z = f";
        "ComplexPlot3D" => complex_plot_3d, "complex_plot_3d(|z| f, (-2 - 2*i)..(2 + 2*i)): ln(1 + abs(f)) as height, the angle of f as hue, with a ring at each power of 2; mesh: [[x, ...], [y, ...]] draws lines at these places";
        "ParametricPlot3D" => parametric_plot_3d, "parametric_plot_3d(|u, v| [fx, fy, fz], a..b, c..d): a surface; with one range a curve";
        "RevolutionPlot3D" => revolution_plot_3d, "revolution_plot_3d(|r| fz, a..b), revolution_plot_3d(|t| [fr, fz], a..b): a curve turned around the z axis";
        "SphericalPlot3D" => spherical_plot_3d, "spherical_plot_3d(|theta, phi| r, 0..pi, 0..2*pi): a distance over all directions";
        "ContourPlot3D" => contour_plot_3d, "contour_plot_3d(|x, y, z| f == g, a..b, c..d, e..f): the surface where f equals g";
    }
    data_plots! { r,
        "ListPlot3D" => list_plot_3d, "list_plot_3d([[z, ...], ...]), list_plot_3d([[x, y, z], ...]): a surface through data";
        "ListPointPlot3D" => list_point_plot_3d, "list_point_plot_3d([[x, y, z], ...]): points in space";
    }
}

fn sub(a: Point3, b: Point3) -> Point3 {
    std::array::from_fn(|i| a[i] - b[i])
}

fn cross(a: Point3, b: Point3) -> Point3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn length(a: Point3) -> f64 {
    a[0].hypot(a[1]).hypot(a[2])
}

fn unit(a: Point3) -> Option<Point3> {
    let l = length(a);
    (l > 0.0 && l.is_finite()).then(|| a.map(|x| x / l))
}

fn finite(p: &Point3) -> bool {
    p.iter().all(|x| x.is_finite())
}

impl Mesh3D {
    /// The point `t` of the way from one to another, with their normal and colour mixed the same.
    fn between(&mut self, a: u32, b: u32, t: f64) -> u32 {
        let (i, j) = (a as usize, b as usize);
        let mix = |a: Point3, b: Point3| std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t);
        self.positions.push(mix(self.positions[i], self.positions[j]));
        if !self.normals.is_empty() {
            self.normals.push(unit(mix(self.normals[i], self.normals[j])).unwrap_or(self.normals[i]));
        }
        if !self.colors.is_empty() {
            self.colors.push(self.colors[i].mix(self.colors[j], t));
        }
        self.positions.len() as u32 - 1
    }

    /// Cuts off what lies below or above a range of one coordinate, exactly at its ends.
    fn clip(&mut self, axis: usize, [lo, hi]: [f64; 2]) {
        // A triangle from beyond one end to beyond the other joins the sides of a pole.
        self.triangles.retain(|t| {
            let z = t.map(|i| self.positions[i as usize][axis]);
            !(z.iter().any(|z| *z > hi) && z.iter().any(|z| *z < lo))
        });
        for (end, sign) in [(hi, -1.0), (lo, 1.0)] {
            let room: Vec<f64> = self.positions.iter().map(|p| sign * (p[axis] - end)).collect();
            if room.iter().all(|r| *r >= 0.0) {
                continue;
            }
            let mut cuts: HashMap<[u32; 2], u32> = HashMap::new();
            let mut cut = |mesh: &mut Mesh3D, a: u32, b: u32| {
                let key = [a.min(b), a.max(b)];
                *cuts.entry(key).or_insert_with(|| {
                    let (p, q) = (room[key[0] as usize], room[key[1] as usize]);
                    let new = mesh.between(key[0], key[1], p / (p - q));
                    mesh.positions[new as usize][axis] = end;
                    new
                })
            };
            let inside = |i: u32| room[i as usize] >= 0.0;
            for t in std::mem::take(&mut self.triangles) {
                let mut kept = Vec::with_capacity(4);
                for k in 0..3 {
                    let (a, b) = (t[k], t[(k + 1) % 3]);
                    if inside(a) {
                        kept.push(a);
                    }
                    if inside(a) != inside(b) {
                        kept.push(cut(self, a, b));
                    }
                }
                self.triangles.extend((2..kept.len()).map(|k| [kept[0], kept[k - 1], kept[k]]));
            }
            for line in std::mem::take(&mut self.lines) {
                let mut piece = Vec::new();
                for (k, i) in line.iter().enumerate() {
                    if let Some(before) = k.checked_sub(1).map(|k| line[k]) {
                        if inside(before) != inside(*i) {
                            piece.push(cut(self, before, *i));
                            if !inside(*i) {
                                self.lines.push(std::mem::take(&mut piece));
                            }
                        }
                    }
                    if inside(*i) {
                        piece.push(*i);
                    }
                }
                self.lines.push(piece);
            }
        }
        self.compact();
    }

    /// Drops the points nothing uses.
    fn compact(&mut self) {
        self.lines.retain(|l| l.len() > 1);
        let mut to = vec![u32::MAX; self.positions.len()];
        let mut kept = Vec::new();
        for i in self.triangles.iter_mut().flatten().chain(self.lines.iter_mut().flatten()) {
            if to[*i as usize] == u32::MAX {
                to[*i as usize] = kept.len() as u32;
                kept.push(*i as usize);
            }
            *i = to[*i as usize];
        }
        self.positions = kept.iter().map(|i| self.positions[*i]).collect();
        if !self.normals.is_empty() {
            self.normals = kept.iter().map(|i| self.normals[*i]).collect();
        }
        if !self.colors.is_empty() {
            self.colors = kept.iter().map(|i| self.colors[*i]).collect();
        }
    }

    /// Adds the lines along the surface where a number given for each point has one of the levels.
    fn add_isolines(&mut self, values: &[f64], levels: &[f64]) {
        let triangles = std::mem::take(&mut self.triangles);
        for level in levels {
            let mut cuts: HashMap<[u32; 2], u32> = HashMap::new();
            let mut pieces = Vec::new();
            for t in &triangles {
                let above = t.map(|i| values[i as usize] >= *level);
                let mut ends = Vec::with_capacity(2);
                for k in 0..3 {
                    let (a, b) = (t[k], t[(k + 1) % 3]);
                    if above[k] != above[(k + 1) % 3] {
                        let key = [a.min(b), a.max(b)];
                        let end = *cuts.entry(key).or_insert_with(|| {
                            let (p, q) = (values[key[0] as usize], values[key[1] as usize]);
                            let t = (level - p) / (q - p);
                            if t <= 0.0 { key[0] } else if t >= 1.0 { key[1] } else { self.between(key[0], key[1], t) }
                        });
                        ends.push(end);
                    }
                }
                if let [a, b] = ends[..] {
                    if a != b {
                        pieces.push([a, b]);
                    }
                }
            }
            self.lines.extend(stitch(&pieces));
        }
        self.triangles = triangles;
    }

    /// Normals from the triangles around each point, weighted by their size.
    fn smooth(&mut self) {
        let mut sums = vec![[0.0; 3]; self.positions.len()];
        for t in &self.triangles {
            let [a, b, c] = t.map(|i| self.positions[i as usize]);
            let n = cross(sub(b, a), sub(c, a));
            for i in t {
                sums[*i as usize] = std::array::from_fn(|k| sums[*i as usize][k] + n[k]);
            }
        }
        self.normals = sums.into_iter().map(|n| unit(n).unwrap_or([0.0, 0.0, 1.0])).collect();
    }
}

/// A surface through a grid of points in rows; there is a hole around a point that is not finite. `drawn` columns and rows
/// between the first and the last become lines, `None` for no lines at all.
fn woven(positions: Vec<Point3>, columns: usize, drawn: Option<[usize; 2]>) -> Mesh3D {
    let rows = positions.len() / columns;
    let at = |i: usize, j: usize| (j * columns + i) as u32;
    let known = |i: u32| finite(&positions[i as usize]);
    let mut triangles = Vec::with_capacity(2 * positions.len());
    let near = |a: u32, b: u32| length(sub(positions[a as usize], positions[b as usize]));
    let mut add = |t: [u32; 3]| {
        // A corner where the grid shrinks to a point has no area.
        if t.iter().all(|i| known(*i)) && near(t[0], t[1]) > 0.0 && near(t[1], t[2]) > 0.0 && near(t[2], t[0]) > 0.0 {
            triangles.push(t);
        }
    };
    for j in 0..rows - 1 {
        for i in 0..columns - 1 {
            let [a, b, c, d] = [at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1)];
            // The shorter diagonal, or the one that leaves out a hole.
            if known(a) && known(c) && (near(a, c) <= near(b, d) || !known(b) || !known(d)) {
                add([a, b, c]);
                add([a, c, d]);
            } else {
                add([a, b, d]);
                add([b, c, d]);
            }
        }
    }
    let mut lines = Vec::new();
    if let Some(drawn) = drawn {
        let mut line = |points: &mut dyn Iterator<Item = u32>| {
            let mut piece = Vec::new();
            for p in points {
                if known(p) {
                    piece.push(p);
                } else {
                    lines.push(std::mem::take(&mut piece));
                }
            }
            lines.push(piece);
        };
        let places = |n: usize, cells: usize| {
            let mut all: Vec<usize> = (0..=n + 1).map(|k| (k * cells + (n + 1) / 2) / (n + 1)).collect();
            all.dedup();
            all
        };
        places(drawn[0], columns - 1).into_iter().for_each(|i| line(&mut (0..rows).map(|j| at(i, j))));
        places(drawn[1], rows - 1).into_iter().for_each(|j| line(&mut (0..columns).map(|i| at(i, j))));
    }
    lines.retain(|l| l.len() > 1);
    Mesh3D { positions, triangles, lines, ..Default::default() }
}

/// A surface by two parameters, with the normals of the function. The parameters of each point come with it.
fn surface(f: &mut dyn FnMut([f64; 2]) -> Point3, u: &Range, v: &Range, cells: [usize; 2], drawn: Option<[usize; 2]>) -> (Mesh3D, Vec<[f64; 2]>) {
    let at = |r: &Range, i: usize, n: usize| if i == n { r.hi } else { r.lo + (r.hi - r.lo) * i as f64 / n as f64 };
    let places: Vec<[f64; 2]> = (0..=cells[1]).flat_map(|j| (0..=cells[0]).map(move |i| [i, j])).map(|[i, j]| [at(u, i, cells[0]), at(v, j, cells[1])]).collect();
    let positions = places.iter().map(|p| f(*p)).collect();
    let mut mesh = woven(positions, cells[0] + 1, drawn);
    mesh.smooth();
    let extent = [u.hi - u.lo, v.hi - v.lo];
    let mut normal = |p: [f64; 2]| {
        let mut slope = |k: usize| {
            let mut side = |sign: f64| {
                let mut q = p;
                q[k] += sign * 1e-5 * extent[k];
                Some(f(q)).filter(finite)
            };
            // One side is enough at the edge of the domain.
            let (back, ahead) = (side(-1.0), side(1.0));
            let here = if back.is_none() || ahead.is_none() { Some(f(p)).filter(finite) } else { None };
            unit(sub(ahead.or(here)?, back.or(here)?))
        };
        let (along, across) = (slope(0)?, slope(1)?);
        unit(cross(along, across).map(|x| if x.abs() < 1e-9 { 0.0 } else { x }))
    };
    let middle = [0.5 * (u.lo + u.hi), 0.5 * (v.lo + v.hi)];
    for (i, p) in places.iter().enumerate() {
        if !finite(&mesh.positions[i]) {
            continue;
        }
        // Where the grid shrinks to a point (a sphere's pole) the normal is that close by.
        let inwards = [0, 1].map(|k| p[k] + 1e-4 * (middle[k] - p[k]));
        if let Some(n) = normal(*p).or_else(|| normal(inwards)) {
            mesh.normals[i] = n;
        }
    }
    (mesh, places)
}

/// How a surface gets its colours.
enum Coloring {
    /// The style's one colour.
    Plain,
    /// By one number of each point.
    Map(ColorMap),
    /// By a function of all numbers of each point, each from 0 to 1 over the surface if `scaled`.
    Function { f: Expr, scaled: bool },
}

impl Coloring {
    /// From the options; with a style and no colour function the style colours the surface.
    fn read(options: &mut Options, styles: &[Vec<Directive>], usual: Option<ColorMap>) -> Result<Coloring> {
        let scaled = options.flag("ColorFunctionScaling", true)?;
        let own = styles.iter().flatten().any(|d| matches!(d, Directive::Color(_)));
        let Some(e) = options.take("ColorFunction") else {
            return Ok(usual.filter(|_| !own).map_or(Coloring::Plain, Coloring::Map));
        };
        if e.is_sym("None") {
            return Ok(Coloring::Plain);
        }
        Ok(match ColorMap::from_expr(&e) {
            Some(map) => Coloring::Map(map),
            None if e.as_sym().is_some() || e.args_of("Function").is_some() => Coloring::Function { f: e, scaled },
            None => return wrong(format!("`{e}` is no colour function: {}, a list of colours, or a function", ColorMap::NAMED.map(|m| m.0).join(", "))),
        })
    }

    /// Colours the points of a mesh. `numbers` has a list for each number of a point; a map goes over the first of them.
    fn paint(&self, env: &mut Env, mesh: &mut Mesh3D, numbers: &[Vec<f64>], shown: Option<[f64; 2]>) -> Result<()> {
        let extent = |values: &[f64]| {
            let known = values.iter().zip(&mesh.positions).filter(|(v, p)| v.is_finite() && finite(p));
            known.fold([f64::INFINITY, f64::NEG_INFINITY], |[a, b], (v, _)| [a.min(*v), b.max(*v)])
        };
        let place = |v: f64, [lo, hi]: [f64; 2]| if hi > lo { ((v - lo) / (hi - lo)).clamp(0.0, 1.0) } else { 0.5 };
        mesh.colors = match self {
            Coloring::Plain => return Ok(()),
            Coloring::Map(map) => {
                let range = shown.unwrap_or_else(|| extent(&numbers[0]));
                numbers[0].iter().map(|v| map.at(place(*v, range))).collect()
            }
            Coloring::Function { f, scaled } => {
                // A function takes the point first: x, y, z, then the parameters.
                let coordinates = [0, 1, 2].map(|k| mesh.positions.iter().map(|p| p[k]).collect::<Vec<f64>>());
                let all: Vec<&Vec<f64>> = coordinates.iter().chain(&numbers[1..]).collect();
                let ranges: Vec<[f64; 2]> = all.iter().enumerate().map(|(k, v)| if k == 2 { shown.unwrap_or_else(|| extent(v)) } else { extent(v) }).collect();
                let first = extent(&numbers[0]);
                let mut colors = Vec::with_capacity(mesh.positions.len());
                for (i, p) in mesh.positions.iter().enumerate() {
                    if !finite(p) {
                        colors.push(Color::rgb(0.5, 0.5, 0.5));
                        continue;
                    }
                    if f.is_sym("Hue") || f.is_sym("GrayLevel") {
                        // Of one number, like a map; their further arguments are no coordinates.
                        colors.push(color_of(env, f, &[place(numbers[0][i], shown.unwrap_or(first))])?);
                        continue;
                    }
                    let args: Vec<f64> = all.iter().zip(&ranges).map(|(v, r)| if *scaled { place(v[i], *r) } else { v[i] }).collect();
                    colors.push(color_of(env, f, &args)?);
                }
                colors
            }
        };
        Ok(())
    }
}

/// What all plots of surfaces read from their options.
struct Look {
    styles: Vec<Vec<Directive>>,
    coloring: Coloring,
    cells: [usize; 2],
    drawn: Option<[usize; 2]>,
}

impl Look {
    fn read(options: &mut Options, cells: usize, usual: Option<ColorMap>) -> Result<Look> {
        let styles = options.styles("PlotStyle")?;
        let coloring = Coloring::read(options, &styles, usual)?;
        Ok(Look { coloring, cells: options.counts("PlotPoints", cells, 2)?, drawn: drawn(options)?, styles })
    }

    /// The surface with its style in a group of its own.
    fn node(&self, i: usize, mesh: Mesh3D) -> Node3 {
        let mut nodes = match self.coloring {
            Coloring::Plain => vec![Node3::Style(Directive::Color(Color::of_series(i)))],
            _ => Vec::new(),
        };
        if !self.styles.is_empty() {
            nodes.extend(self.styles[i % self.styles.len()].iter().cloned().map(Node3::Style));
        }
        nodes.push(Node3::Mesh(mesh.into()));
        Node3::Group(nodes)
    }
}

/// `Mesh`: how many lines each way, 15 unless it says so.
fn drawn(options: &mut Options) -> Result<Option<[usize; 2]>> {
    options.take("Mesh").map_or(Ok(Some([15; 2])), |e| line_counts(&e))
}

fn line_counts(e: &Expr) -> Result<Option<[usize; 2]>> {
    if e.is_sym("None") || *e == Expr::Bool(false) {
        return Ok(None);
    }
    let n: Vec<f64> = each(e).iter().map(expr::number).collect::<Result<_>>()?;
    match n[..] {
        [n] if n >= 0.0 => Ok(Some([n as usize; 2])),
        [u, v] if u >= 0.0 && v >= 0.0 => Ok(Some([u as usize, v as usize])),
        _ => wrong(format!("Mesh is a number of lines, one for each direction, or None, not `{e}`")),
    }
}

/// The frame of a height over a plane.
fn height_frame(x: &Range, y: &Range) -> Frame3 {
    let mut frame = Frame3 { show_axes: true, box_ratios: Some([1.0, 1.0, 0.45]), ..Default::default() };
    frame.axes[0].range = Some([x.lo, x.hi]);
    frame.axes[1].range = Some([y.lo, y.hi]);
    frame
}

/// A height as far as a mesh can hold it: a pole is cut off, but is no hole.
fn tall(z: f64) -> f64 {
    z.clamp(-1e12, 1e12)
}

/// A bare range for the picture: something to see also where all heights are one.
fn opened([lo, hi]: [f64; 2]) -> [f64; 2] {
    if hi > lo { [lo, hi] } else { [lo - 0.5, hi + 0.5] }
}

fn nothing_to_show<T>(e: &Expr) -> Result<T> {
    wrong(format!("`{e}` has no real points in this range"))
}

fn plot_3d(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let ([x, y], rest) = ranges::<2>("Plot3D", specs)?;
    let mut options = Options::new("Plot3D", rest)?;
    let functions = each(e);
    let look = Look::read(&mut options, 64, (functions.len() == 1).then_some(ColorMap::Viridis))?;
    let mut frame = height_frame(&x, &y);
    options.frame3(&mut frame)?;
    let mut made = Vec::new();
    for f in &functions {
        let mut f = Sampler::new(env, std::slice::from_ref(f), &[x.x, y.x], &[x.lo + 0.382 * (x.hi - x.lo), y.lo + 0.382 * (y.hi - y.lo)])?;
        made.push(surface(&mut |p| [p[0], p[1], tall(f.value(&p))], &x, &y, look.cells, look.drawn));
        f.finish()?;
    }
    let heights = || made.iter().flat_map(|m| m.0.positions.iter().map(|p| p[2]));
    let Some(shown) = frame.axes[2].range.or_else(|| robust_range(heights())).map(opened) else { return nothing_to_show(e) };
    let mut nodes = Vec::new();
    for (i, (mut mesh, _)) in made.into_iter().enumerate() {
        let z = mesh.positions.iter().map(|p| p[2]).collect();
        look.coloring.paint(env, &mut mesh, &[z], Some(shown))?;
        mesh.clip(2, shown);
        nodes.push(look.node(i, mesh));
    }
    frame.axes[2].range = Some(shown);
    Ok(Graphic::D3(Graphic3D { nodes, frame }))
}

/// Lines on the surface of a complex function besides those of its values.
enum ComplexMesh {
    None,
    Usual,
    /// So many each way.
    Counts([usize; 2]),
    /// At these real and imaginary parts.
    Places([Vec<f64>; 2]),
}

impl ComplexMesh {
    fn read(options: &mut Options) -> Result<ComplexMesh> {
        let Some(e) = options.take("Mesh") else { return Ok(ComplexMesh::Usual) };
        match e.items().as_deref() {
            Some([x, y]) if x.is_list() || y.is_list() => {
                let places = |e: &Expr| if e.is_sym("None") { Ok(Vec::new()) } else { each(e).iter().map(expr::number).collect::<Result<Vec<_>>>() };
                Ok(ComplexMesh::Places([places(x)?, places(y)?]))
            }
            _ => Ok(line_counts(&e)?.map_or(ComplexMesh::None, ComplexMesh::Counts)),
        }
    }
}

/// The top of a relief, whose heights at a pole itself do not count: that of its bulk and half as much again, so a pole is an open rim and does not flatten the rest.
fn relief_top(heights: &[f64]) -> Option<f64> {
    let mut all: Vec<f64> = heights.iter().copied().filter(|h| *h <= f64::MAX.ln()).collect();
    all.sort_by(f64::total_cmp);
    let highest = *all.last()?;
    let bulk = all[(all.len() - 1) * 19 / 20];
    // Where nearly all is flat, the few others are what there is to see.
    Some(if bulk > 1e-9 * highest { highest.min(1.5 * bulk) } else { highest })
}

fn complex_plot_3d(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let Some((spec, rest)) = specs.split_first() else { return wrong("complex_plot_3d(|z| f, from..to)") };
    let at = complex_range("ComplexPlot3D", spec)?;
    let mut options = Options::new("ComplexPlot3D", rest)?;
    let lines = ComplexMesh::read(&mut options)?;
    let look = Look::read(&mut options, 96, Some(ColorMap::default()))?;
    let mut frame = height_frame(&at[0], &at[1]);
    options.frame3(&mut frame)?;
    let mut f = complex_function(env, e, &at)?;
    let mut value = |p: [f64; 2]| f.complex(Cx::new(p[0], p[1]));
    let drawn = if let ComplexMesh::Counts(n) = lines { Some(n) } else { None };
    let (mut mesh, places) = surface(&mut |p| [p[0], p[1], tall(value(p).abs().ln_1p())], &at[0], &at[1], look.cells, drawn);
    let values: Vec<Cx> = places.iter().map(|p| value(*p)).collect();
    f.finish()?;
    let turns = || values.iter().map(|w| w.arg() / std::f64::consts::TAU);
    let heights: Vec<f64> = mesh.positions.iter().map(|p| p[2]).collect();
    let Some(top) = relief_top(&heights) else { return nothing_to_show(e) };
    let range = frame.axes[2].range.unwrap_or([0.0, if top > 0.0 { top } else { 1.0 }]);
    match &look.coloring {
        // The hue is what this plot is about; a function gets x, y, the height and the angle.
        Coloring::Map(map) if *map == ColorMap::default() => {
            mesh.colors = values.iter().zip(domain_steps(&values, look.cells[0] + 1)).map(|(w, steps)| domain_shade(*w, steps)).collect();
        }
        Coloring::Map(map) => mesh.colors = turns().map(|t| map.at(t + 0.5)).collect(),
        other => other.paint(env, &mut mesh, &[heights, turns().collect()], Some(range))?,
    }
    if !matches!(lines, ComplexMesh::None) {
        let sizes: Vec<f64> = values.iter().map(|w| w.abs().clamp(1e-300, 1e300).log2()).collect();
        mesh.add_isolines(&sizes, &ring_levels(values.iter().map(|w| w.abs())));
        // The angles of the eighths of a turn: each line is one of them and the opposite one.
        for k in 0..4 {
            let back = Cx::polar(1.0, -f64::from(k) * std::f64::consts::FRAC_PI_4);
            let across: Vec<f64> = values.iter().map(|w| if w.is_finite() { (*w * back).im / w.abs().max(1e-300) } else { 0.0 }).collect();
            mesh.add_isolines(&across, &[0.0]);
        }
    }
    if let ComplexMesh::Places(given) = &lines {
        for (k, given) in given.iter().enumerate() {
            let along: Vec<f64> = places.iter().map(|p| p[k]).collect();
            mesh.add_isolines(&along, given);
        }
    }
    mesh.clip(2, range);
    let axis = &mut frame.axes[2];
    axis.range = Some(range);
    if axis.ticks.is_none() {
        // Marked with the size itself.
        let sizes = [0.0, 0.5].into_iter().chain((0..60).map(|k| f64::from(k).exp2()));
        let marks: Vec<f64> = sizes.filter(|s| (range[0]..=range[1]).contains(&s.ln_1p())).collect();
        let step = marks.len().div_ceil(8).max(1);
        axis.ticks = Some(marks.into_iter().step_by(step).map(|s| (s.ln_1p(), if s.fract() == 0.0 && s < 1e15 { Expr::int(s as i64) } else { Expr::Real(s) })).collect());
    }
    Ok(Graphic::D3(Graphic3D { nodes: vec![look.node(0, mesh)], frame }))
}

/// The frame of a body: its own proportions.
fn body_frame() -> Frame3 {
    Frame3 { show_axes: true, ..Default::default() }
}

/// Surfaces by two parameters, each with the numbers of its points that give the colours.
fn bodies(env: &mut Env, look: &Look, made: Vec<(Mesh3D, Vec<Vec<f64>>)>, frame: Frame3, e: &Expr) -> Result<Graphic> {
    if made.iter().all(|m| m.0.triangles.is_empty()) {
        return nothing_to_show(e);
    }
    let mut nodes = Vec::new();
    for (i, (mut mesh, numbers)) in made.into_iter().enumerate() {
        look.coloring.paint(env, &mut mesh, &numbers, None)?;
        for (axis, a) in frame.axes.iter().enumerate() {
            if let Some(range) = a.range {
                mesh.clip(axis, range);
            }
        }
        mesh.compact();
        nodes.push(look.node(i, mesh));
    }
    Ok(Graphic::D3(Graphic3D { nodes, frame }))
}

fn column(values: impl Iterator<Item = f64>) -> Vec<f64> {
    values.collect()
}

fn parametric_plot_3d(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    if specs.get(1).is_none_or(|s| s.args_of("List").is_none_or(|l| l.len() != 3 || l[0].as_sym().is_none())) {
        return space_curve(env, e, specs);
    }
    let ([u, v], rest) = ranges::<2>("ParametricPlot3D", specs)?;
    let mut options = Options::new("ParametricPlot3D", rest)?;
    let functions = vectors::<3>("ParametricPlot3D", e)?;
    let look = Look::read(&mut options, 80, (functions.len() == 1).then_some(ColorMap::Viridis))?;
    let mut frame = body_frame();
    options.frame3(&mut frame)?;
    let mut made = Vec::new();
    for xyz in &functions {
        let mut f = Sampler::new(env, xyz, &[u.x, v.x], &[u.lo + 0.382 * (u.hi - u.lo), v.lo + 0.382 * (v.hi - v.lo)])?;
        let (mesh, places) = surface(&mut |p| f.at::<3>(&p), &u, &v, look.cells, look.drawn);
        f.finish()?;
        let numbers = vec![column(mesh.positions.iter().map(|p| p[2])), column(places.iter().map(|p| p[0])), column(places.iter().map(|p| p[1]))];
        made.push((mesh, numbers));
    }
    bodies(env, &look, made, frame, e)
}

fn space_curve(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let ([t], rest) = ranges::<1>("ParametricPlot3D", specs)?;
    let mut options = Options::new("ParametricPlot3D", rest)?;
    let styles = options.styles("PlotStyle")?;
    let coloring = Coloring::read(&mut options, &styles, None)?;
    let first = options.count("PlotPoints", 800, 2)?;
    let thick = options.take("TubeRadius");
    let mut frame = body_frame();
    options.frame3(&mut frame)?;
    let mut lines = Vec::new();
    for xyz in vectors::<3>("ParametricPlot3D", e)? {
        let mut f = Sampler::new(env, &xyz, &[t.x], &[t.lo + 0.382 * (t.hi - t.lo)])?;
        lines.push(path(&mut |t| f.at::<3>(&[t]), [t.lo, t.hi], first));
        f.finish()?;
    }
    let mut bounds = super::Bounds::EMPTY;
    lines.iter().flatten().flatten().for_each(|p| bounds.add(*p));
    if bounds.range(0).is_none() {
        return nothing_to_show(e);
    }
    let radius = match thick {
        Some(e) if e.is_sym("None") || e.is_zero() => None,
        Some(e) => Some(expr::number(&e)?),
        None => Some(0.006 * length(sub(bounds.max, bounds.min))),
    };
    let make = |path: Vec<Point3>| match radius {
        Some(radius) => Node3::Tube { path, radius },
        None => Node3::Line(path),
    };
    let mut nodes = Vec::new();
    for (i, pieces) in lines.into_iter().enumerate() {
        let mut style = vec![Directive::Color(Color::of_series(i)), Directive::Thickness(Size::Points(2.0))];
        if !styles.is_empty() {
            style.extend_from_slice(&styles[i % styles.len()]);
        }
        let mut curve: Vec<Node3> = style.into_iter().map(Node3::Style).collect();
        if matches!(coloring, Coloring::Plain) {
            curve.extend(pieces.into_iter().map(make));
        } else {
            // The colour goes with the length along the curve, in short pieces of one colour.
            let whole: f64 = pieces.iter().flat_map(|p| p.windows(2)).map(|w| length(sub(w[1], w[0]))).sum();
            let mut along = 0.0;
            let mut points = Mesh3D::default();
            let mut places = Vec::new();
            let mut parts = Vec::new();
            for piece in &pieces {
                let mut part = vec![piece[0]];
                let mut start = along;
                for w in piece.windows(2) {
                    along += length(sub(w[1], w[0]));
                    part.push(w[1]);
                    if along - start > whole / 160.0 || std::ptr::eq(&w[1], &piece[piece.len() - 1]) {
                        points.positions.push(part[part.len() / 2]);
                        places.push(0.5 * (start + along) / whole);
                        parts.push(std::mem::replace(&mut part, vec![w[1]]));
                        start = along;
                    }
                }
            }
            coloring.paint(env, &mut points, &[places.clone(), places], None)?;
            for (part, color) in parts.into_iter().zip(points.colors) {
                curve.push(Node3::Style(Directive::Color(color)));
                curve.push(make(part));
            }
        }
        nodes.push(Node3::Group(curve));
    }
    Ok(Graphic::D3(Graphic3D { nodes, frame }))
}

/// A whole turn unless a second range says otherwise.
fn turn_or(name: &str, specs: &[Expr], angle: &str) -> Result<([Range; 2], usize)> {
    if specs.get(1).is_some_and(Expr::is_list) && specs[1].args_of("List").is_some_and(|l| l.first().is_some_and(|x| x.as_sym().is_some())) {
        return Ok((ranges::<2>(name, specs)?.0, 2));
    }
    let ([a], _) = ranges::<1>(name, specs)?;
    Ok(([a, Range { x: crate::expr::SymId::new(angle), lo: 0.0, hi: std::f64::consts::TAU, unit: None }], 1))
}

fn revolution_plot_3d(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let ([t, angle], used) = turn_or("RevolutionPlot3D", specs, "angle$")?;
    let mut options = Options::new("RevolutionPlot3D", &specs[used..])?;
    // {fr, fz} is one curve, {{f}, {g}} are several heights.
    let curves: Vec<[Expr; 2]> = match e.items().as_deref() {
        Some([r, z]) if !r.is_list() && !z.is_list() => vec![[r.clone(), z.clone()]],
        Some(all) => all.iter().map(|c| match c.items().as_deref() {
            Some([r, z]) => Ok([r.clone(), z.clone()]),
            Some([z]) => Ok([Expr::Sym(t.x), z.clone()]),
            None => Ok([Expr::Sym(t.x), c.clone()]),
            _ => wrong(format!("`{c}` is no curve [fr, fz]")),
        }).collect::<Result<_>>()?,
        None => vec![[Expr::Sym(t.x), e.clone()]],
    };
    let look = Look::read(&mut options, 80, (curves.len() == 1).then_some(ColorMap::Viridis))?;
    let mut frame = body_frame();
    options.frame3(&mut frame)?;
    let mut made = Vec::new();
    for curve in &curves {
        let mut f = Sampler::new(env, curve, &[t.x, angle.x], &[t.lo + 0.382 * (t.hi - t.lo), angle.lo + 0.382 * (angle.hi - angle.lo)])?;
        let (mesh, places) = surface(&mut |p| {
            let [r, z] = f.at::<2>(&p);
            [r * p[1].cos(), r * p[1].sin(), tall(z)]
        }, &t, &angle, look.cells, look.drawn);
        f.finish()?;
        let numbers = vec![column(mesh.positions.iter().map(|p| p[2])), column(places.iter().map(|p| p[0])), column(places.iter().map(|p| p[1]))];
        made.push((mesh, numbers));
    }
    if frame.axes[2].range.is_none() {
        // A pole on the axis is cut like that of any height.
        let heights: Vec<f64> = made.iter().flat_map(|m| m.0.positions.iter().map(|p| p[2])).filter(|z| z.is_finite()).collect();
        let highest = heights.iter().fold(0.0, |a: f64, z| a.max(z.abs()));
        frame.axes[2].range = robust_range(heights.iter().copied()).filter(|r| highest > r[0].abs().max(r[1].abs()) * 1.0001);
    }
    bodies(env, &look, made, frame, e)
}

fn spherical_plot_3d(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let ([theta, phi], rest) = ranges::<2>("SphericalPlot3D", specs)?;
    let mut options = Options::new("SphericalPlot3D", rest)?;
    let distances = each(e);
    let look = Look::read(&mut options, 96, (distances.len() == 1).then_some(ColorMap::Viridis))?;
    let mut frame = body_frame();
    options.frame3(&mut frame)?;
    let mut made = Vec::new();
    for r in &distances {
        let mut f = Sampler::new(env, std::slice::from_ref(r), &[theta.x, phi.x], &[theta.lo + 0.382 * (theta.hi - theta.lo), phi.lo + 0.382 * (phi.hi - phi.lo)])?;
        let (mesh, places) = surface(&mut |p| {
            let r = f.value(&p);
            let ((st, ct), (sp, cp)) = (p[0].sin_cos(), p[1].sin_cos());
            [r * st * cp, r * st * sp, r * ct]
        }, &theta, &phi, look.cells, look.drawn);
        let distance: Vec<f64> = places.iter().map(|p| f.value(p)).collect();
        f.finish()?;
        // A map colours the distance; a function gets x, y, z, theta, phi, r.
        made.push((mesh, vec![distance.clone(), column(places.iter().map(|p| p[0])), column(places.iter().map(|p| p[1])), distance]));
    }
    bodies(env, &look, made, frame, e)
}

/// The corners of a cube are numbered by their coordinates: bit 0 for x, 1 for y, 2 for z. Each face's corners go
/// counterclockwise as seen from outside.
fn faces() -> [[usize; 4]; 6] {
    std::array::from_fn(|f| {
        let (a, high) = (f / 2, f % 2);
        let (b, c) = ((a + 1) % 3, (a + 2) % 3);
        let around = [0, 1 << b, 1 << b | 1 << c, 1 << c].map(|corner| corner | high << a);
        if high == 1 { around } else { [around[3], around[2], around[1], around[0]] }
    })
}

/// The number from 0 to 11 of the edge between two corners.
fn edge(a: usize, b: usize) -> usize {
    let axis = (a ^ b).trailing_zeros() as usize;
    let low = a & b;
    axis * 4 + (low >> ((axis + 1) % 3) & 1) + 2 * (low >> ((axis + 2) % 3) & 1)
}

/// The surface where `f` is 0 inside a box, by marching cubes over `cells` in each direction. Its normals point to where `f`
/// grows, and its triangles go counterclockwise as seen from there.
pub fn implicit(f: &mut dyn FnMut(Point3) -> f64, [x, y, z]: [[f64; 2]; 3], cells: [usize; 3]) -> Mesh3D {
    let ranges = [x, y, z];
    let size = cells.map(|n| n + 1);
    let place = |k: usize, i: usize| if i == cells[k] { ranges[k][1] } else { ranges[k][0] + (ranges[k][1] - ranges[k][0]) * i as f64 / cells[k] as f64 };
    let node = |c: [usize; 3]| (c[2] * size[1] + c[1]) * size[0] + c[0];
    let point = |c: [usize; 3]| -> Point3 { std::array::from_fn(|k| place(k, c[k])) };
    let mut values = Vec::with_capacity(size.iter().product());
    for k in 0..size[2] {
        for j in 0..size[1] {
            values.extend((0..size[0]).map(|i| f(point([i, j, k]))));
        }
    }
    let faces = faces();
    let mut mesh = Mesh3D::default();
    // The surface's point on an edge of the grid, by the edge's lower end and direction; points at one place are one.
    let mut crossed: HashMap<(usize, usize), Option<u32>> = HashMap::new();
    let mut known: HashMap<[u64; 3], u32> = HashMap::new();
    for k in 0..cells[2] {
        for j in 0..cells[1] {
            for i in 0..cells[0] {
                let corner = |c: usize| [i + (c & 1), j + (c >> 1 & 1), k + (c >> 2 & 1)];
                let v: [f64; 8] = std::array::from_fn(|c| values[node(corner(c))]);
                let inside = v.map(|v| v >= 0.0);
                if inside == [true; 8] || inside == [false; 8] || v.iter().any(|v| !v.is_finite()) {
                    continue;
                }
                // From each crossed edge to the next around the piece of surface.
                let mut next = [usize::MAX; 12];
                let mut ends = [[0; 2]; 12];
                for face in &faces {
                    let mut middle = || {
                        let (a, b) = (point(corner(face[0])), point(corner(face[2])));
                        f(std::array::from_fn(|k| 0.5 * (a[k] + b[k]))) >= 0.0
                    };
                    for way in ways_through(face.map(|c| inside[c]), &mut middle) {
                        let [from, to] = way.map(|side| {
                            let (a, b) = (face[side], face[(side + 1) % 4]);
                            ends[edge(a, b)] = [a & b, a | b];
                            edge(a, b)
                        });
                        next[from] = to;
                    }
                }
                for start in 0..12 {
                    let mut at = start;
                    let mut ring = Vec::with_capacity(12);
                    let mut whole = true;
                    while next[at] != usize::MAX {
                        let [low, high] = ends[at].map(corner);
                        let found = *crossed.entry((node(low), at / 4)).or_insert_with(|| {
                            let (a, b) = (point(low), point(high));
                            let along = |t: f64| -> Point3 { std::array::from_fn(|k| a[k] + (b[k] - a[k]) * t) };
                            let t = crossing(&mut |t| f(along(t)), values[node(low)], values[node(high)])?;
                            let p = along(t).map(|x| x + 0.0);
                            Some(*known.entry(p.map(f64::to_bits)).or_insert_with(|| {
                                mesh.positions.push(p);
                                mesh.positions.len() as u32 - 1
                            }))
                        });
                        match found {
                            Some(p) if ring.last() != Some(&p) => ring.push(p),
                            Some(_) => {}
                            None => whole = false,
                        }
                        at = std::mem::replace(&mut next[at], usize::MAX);
                    }
                    if ring.len() > 1 && ring.first() == ring.last() {
                        ring.pop();
                    }
                    if whole && ring.len() > 2 {
                        fan(&mut mesh, &ring);
                    }
                }
            }
        }
    }
    let steps: Point3 = std::array::from_fn(|k| 1e-5 * (ranges[k][1] - ranges[k][0]));
    mesh.smooth();
    for (p, n) in mesh.positions.iter().zip(&mut mesh.normals) {
        let slope = std::array::from_fn(|k| {
            let mut to = |sign: f64| {
                let mut q = *p;
                q[k] += sign * steps[k];
                f(q)
            };
            (to(1.0) - to(-1.0)) / (2.0 * steps[k])
        });
        // Those of the triangles stay where the function has no slope.
        *n = unit(slope).unwrap_or(*n);
    }
    mesh
}

/// Triangles inside a ring of points, from the corner whose lines to the others are the shortest.
fn fan(mesh: &mut Mesh3D, ring: &[u32]) {
    let n = ring.len();
    let at = |i: usize| ring[i % n];
    let far = |s: usize| (2..n - 1).map(|k| length(sub(mesh.positions[at(s) as usize], mesh.positions[at(s + k) as usize]))).sum::<f64>();
    let start = if n == 3 { 0 } else { (0..n).min_by(|a, b| far(*a).total_cmp(&far(*b))).unwrap_or(0) };
    mesh.triangles.extend((1..n - 1).map(|k| [at(start), at(start + k), at(start + k + 1)]));
}

fn contour_plot_3d(env: &mut Env, e: &Expr, specs: &[Expr]) -> Result<Graphic> {
    let (at, rest) = ranges::<3>("ContourPlot3D", specs)?;
    let mut options = Options::new("ContourPlot3D", rest)?;
    let styles = options.styles("ContourStyle")?;
    let coloring = Coloring::read(&mut options, &styles, None)?;
    let cells = options.counts::<3>("PlotPoints", 36, 2)?;
    let lines = drawn(&mut options)?.map(|d| d[0]);
    let given = options.take("Contours");
    let mut frame = Frame3 { show_axes: true, box_ratios: Some([1.0; 3]), ..Default::default() };
    for (axis, r) in frame.axes.iter_mut().zip(&at) {
        axis.range = Some([r.lo, r.hi]);
    }
    options.frame3(&mut frame)?;
    let ends = at.each_ref().map(|r| [r.lo, r.hi]);
    let inputs = at.each_ref().map(|r| r.x);
    let probe = at.each_ref().map(|r| r.lo + 0.382 * (r.hi - r.lo));

    // Every surface with its place among the values.
    let mut found: Vec<(Mesh3D, Option<f64>)> = Vec::new();
    for part in each(e) {
        if let Some([a, b]) = part.args_of("Equal") {
            let mut f = Sampler::new(env, &[minus(a.clone(), b.clone())?], &inputs, &probe)?;
            found.push((implicit(&mut |p| f.value(&p), ends, cells), None));
            f.finish()?;
            continue;
        }
        if matches!(part, Expr::Bool(_)) {
            return wrong(format!("the equation is {part} everywhere"));
        }
        let mut f = Sampler::new(env, std::slice::from_ref(&part), &inputs, &probe)?;
        // A coarse look tells the range of the values.
        const COARSE: usize = 12;
        let coarse = (0..COARSE.pow(3)).map(|n| [n % COARSE, n / COARSE % COARSE, n / COARSE / COARSE]);
        let values: Vec<f64> = coarse.map(|c| f.value(&[0, 1, 2].map(|k| ends[k][0] + (ends[k][1] - ends[k][0]) * (c[k] as f64 + 0.5) / COARSE as f64))).collect();
        let Some([lo, hi]) = robust_range(values.into_iter()) else {
            f.finish()?;
            return nothing_to_show(&part);
        };
        for level in levels(Some(given.clone().unwrap_or_else(|| Expr::int(3))), [lo, hi])? {
            let mesh = implicit(&mut |p| f.value(&p) - level, ends, cells);
            found.push((mesh, Some(if hi > lo { (level - lo) / (hi - lo) } else { 0.5 })));
        }
        f.finish()?;
    }
    if found.iter().all(|f| f.0.triangles.is_empty()) {
        return wrong(format!("`{e}` has no surface in this box"));
    }
    let several = found.len() > 1;
    let mut nodes = Vec::new();
    for (i, (mut mesh, level)) in found.into_iter().enumerate() {
        let heights: Vec<f64> = mesh.positions.iter().map(|p| p[2]).collect();
        coloring.paint(env, &mut mesh, std::slice::from_ref(&heights), Some(ends[2]))?;
        if let Some(n) = lines {
            let [lo, hi] = ends[2];
            mesh.add_isolines(&heights, &(1..=n).map(|k| lo + (hi - lo) * k as f64 / (n + 1) as f64).collect::<Vec<_>>());
        }
        let color = level.map_or_else(|| Color::of_series(i), |l| ColorMap::Viridis.at(l));
        let mut group = vec![Node3::Style(Directive::Color(color))];
        if several && level.is_some() {
            group.push(Node3::Style(Directive::Opacity(0.55)));
        }
        if !styles.is_empty() {
            group.extend(styles[i % styles.len()].iter().cloned().map(Node3::Style));
        }
        mesh.compact();
        group.push(Node3::Mesh(mesh.into()));
        nodes.push(Node3::Group(group));
    }
    Ok(Graphic::D3(Graphic3D { nodes, frame }))
}

/// The triangles between points of the plane whose circles hold no other point (Delaunay). The points differ and are sorted
/// by x, then y.
fn triangulated(p: &[[f64; 2]]) -> Vec<[u32; 3]> {
    let side = |a: usize, b: usize, c: usize| (p[b][0] - p[a][0]) * (p[c][1] - p[a][1]) - (p[b][1] - p[a][1]) * (p[c][0] - p[a][0]);
    let Some(first) = (2..p.len()).find(|k| side(0, 1, *k) != 0.0) else { return Vec::new() };
    // The points before it lie on a line: a fan from the first one beside it.
    let mut triangles: Vec<[usize; 3]> = Vec::new();
    let mut hull: Vec<usize> = (0..=first).collect();
    if side(0, 1, first) < 0.0 {
        hull[..first].reverse();
    }
    triangles.extend((1..first).map(|k| [hull[k - 1], hull[k], first]));
    for new in first + 1..p.len() {
        // It lies outside: a triangle on every side of the outline that faces it.
        let n = hull.len();
        let faces = |k: usize| side(hull[k % n], hull[(k + 1) % n], new) < 0.0;
        let Some(start) = (0..n).find(|k| faces(*k) && !faces(k + n - 1)) else { continue };
        let count = (0..n).take_while(|k| faces(start + k)).count();
        triangles.extend((0..count).map(|k| [hull[(start + k + 1) % n], hull[(start + k) % n], new]));
        hull = (0..=n - count).map(|k| hull[(start + count + k) % n]).chain([new]).collect();
    }
    // Then the side between two triangles turns to the other corners as long as one's circle holds the other's corner.
    let mut beside: HashMap<[usize; 2], usize> = HashMap::new();
    for (i, t) in triangles.iter().enumerate() {
        (0..3).for_each(|k| {
            beside.insert([t[k], t[(k + 1) % 3]], i);
        });
    }
    let mut open: Vec<[usize; 2]> = beside.keys().copied().collect();
    open.sort_unstable();
    // Each turn lowers the surface over a paraboloid, so there is an end; rounding gets a bound.
    let mut turns = 20 * p.len() * p.len().ilog2().max(1) as usize + 1000;
    while let Some([a, b]) = open.pop() {
        let (Some(&s), Some(&t)) = (beside.get(&[a, b]), beside.get(&[b, a])) else { continue };
        let other = |t: [usize; 3]| t.into_iter().find(|c| *c != a && *c != b).unwrap_or(a);
        let (c, d) = (other(triangles[s]), other(triangles[t]));
        let from = |i: usize| [p[i][0] - p[d][0], p[i][1] - p[d][1]];
        let (u, v, w) = (from(a), from(b), from(c));
        let square = |u: [f64; 2]| u[0] * u[0] + u[1] * u[1];
        let det = |u: [f64; 2], v: [f64; 2]| u[0] * v[1] - u[1] * v[0];
        let holds = square(u) * det(v, w) - square(v) * det(u, w) + square(w) * det(u, v);
        let scale = square(u).max(square(v)).max(square(w)).powi(2);
        if holds <= 1e-12 * scale || side(c, d, b) <= 0.0 || side(d, c, a) <= 0.0 || turns == 0 {
            continue;
        }
        turns -= 1;
        beside.remove(&[a, b]);
        beside.remove(&[b, a]);
        (triangles[s], triangles[t]) = ([c, a, d], [d, b, c]);
        for i in [s, t] {
            let t = triangles[i];
            for k in 0..3 {
                let ends = [t[k], t[(k + 1) % 3]];
                beside.insert(ends, i);
                if ends != [c, d] && ends != [d, c] {
                    open.push(ends);
                }
            }
        }
    }
    triangles.into_iter().map(|t| t.map(|i| i as u32)).collect()
}

/// Data in space: heights in rows, over the numbers of their column and row, or points with three coordinates.
enum Spatial {
    Heights { columns: usize, positions: Vec<Point3> },
    Points(Vec<Point3>),
}

fn spatial(plot: &str, e: &Expr) -> Result<Spatial> {
    let rows = each(e);
    let columns = rows.first().and_then(Expr::items).map_or(0, |r| r.len());
    if columns == 0 || rows.iter().any(|r| r.items().is_none_or(|r| r.len() != columns)) {
        return wrong(format!("{} takes rows of heights or points [x, y, z]", names::of_head(plot)));
    }
    let value = |e: &Expr| to_real(e).unwrap_or(f64::NAN);
    if columns == 3 {
        return Ok(Spatial::Points(rows.iter().map(|r| {
            let p = each(r);
            [value(&p[0]), value(&p[1]), value(&p[2])]
        }).filter(finite).collect()));
    }
    let positions = rows.iter().enumerate().flat_map(|(j, r)| each(r).iter().enumerate().map(|(i, z)| [(i + 1) as f64, (j + 1) as f64, value(z)]).collect::<Vec<_>>()).collect();
    Ok(Spatial::Heights { columns, positions })
}

/// `{data_range: [[x0, x1], [y0, y1]]}` for the places of a matrix.
fn placed(options: &mut Options, columns: usize, positions: &mut [Point3]) -> Result<()> {
    let Some(e) = options.take("DataRange") else { return Ok(()) };
    let [x, y] = expr::points::<2>(&e)?.try_into().or_else(|_| wrong("data_range is [[x0, x1], [y0, y1]]"))?;
    let rows = positions.len() / columns;
    let to = |[lo, hi]: [f64; 2], i: f64, n: usize| if n > 1 { lo + (hi - lo) * (i - 1.0) / (n - 1) as f64 } else { lo };
    positions.iter_mut().for_each(|p| *p = [to(x, p[0], columns), to(y, p[1], rows), p[2]]);
    Ok(())
}

fn list_plot_3d(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("ListPlot3D", rest)?;
    let look = Look::read(&mut options, 2, Some(ColorMap::Viridis))?;
    let mut mesh = match spatial("ListPlot3D", e)? {
        Spatial::Heights { columns, mut positions } => {
            if columns < 2 || positions.len() < 2 * columns {
                return wrong("list_plot_3d takes at least two rows and columns");
            }
            env.charge(positions.len() as u64)?;
            placed(&mut options, columns, &mut positions)?;
            // A line for each row and column as long as they are few.
            let rows = positions.len() / columns;
            woven(positions, columns, look.drawn.map(|d| [d[0].min(columns - 2), d[1].min(rows - 2)]))
        }
        Spatial::Points(mut points) => {
            points.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
            points.dedup_by(|b, a| a[0] == b[0] && a[1] == b[1]);
            env.charge(20 * points.len() as u64)?;
            let mut bounds = super::Bounds::EMPTY;
            points.iter().for_each(|p| bounds.add([p[0], p[1]]));
            // In a square, so that no unit decides which triangles are thin.
            let flat: Vec<[f64; 2]> = points.iter().map(|p| std::array::from_fn(|k| (p[k] - bounds.min[k]) / (bounds.max[k] - bounds.min[k]).max(f64::MIN_POSITIVE))).collect();
            let triangles = triangulated(&flat);
            if triangles.is_empty() {
                return wrong("list_plot_3d takes at least three points that are not on a line");
            }
            let mut sides: Vec<[u32; 2]> = triangles.iter().flat_map(|t| (0..3).map(|k| [t[k].min(t[(k + 1) % 3]), t[k].max(t[(k + 1) % 3])])).collect();
            sides.sort_unstable();
            sides.dedup();
            let lines = if look.drawn.is_some() && sides.len() <= 3000 { sides.into_iter().map(Vec::from).collect() } else { Vec::new() };
            Mesh3D { positions: points, triangles, lines, ..Default::default() }
        }
    };
    mesh.smooth();
    let mut frame = Frame3 { show_axes: true, box_ratios: Some([1.0, 1.0, 0.45]), ..Default::default() };
    options.frame3(&mut frame)?;
    let heights = column(mesh.positions.iter().map(|p| p[2]));
    look.coloring.paint(env, &mut mesh, &[heights], frame.axes[2].range)?;
    match frame.axes[2].range {
        Some(range) => mesh.clip(2, range),
        None => mesh.compact(),
    }
    if mesh.triangles.is_empty() {
        return nothing_to_show(e);
    }
    Ok(Graphic::D3(Graphic3D { nodes: vec![look.node(0, mesh)], frame }))
}

fn list_point_plot_3d(env: &mut Env, e: &Expr, rest: &[Expr]) -> Result<Graphic> {
    let mut options = Options::new("ListPointPlot3D", rest)?;
    let styles = options.styles("PlotStyle")?;
    let coloring = Coloring::read(&mut options, &styles, None)?;
    // Rows whose elements are points are several sets.
    let first = |e: &Expr| e.items().and_then(|i| i.first().cloned());
    let nested = first(e).as_ref().and_then(first).is_some_and(|p| p.is_list());
    let sets = if nested { each(e) } else { vec![e.clone()] };
    let mut nodes = Vec::new();
    for (i, set) in sets.iter().enumerate() {
        let points = match spatial("ListPointPlot3D", set)? {
            Spatial::Points(points) => points,
            Spatial::Heights { columns, mut positions } => {
                placed(&mut options, columns, &mut positions)?;
                positions.retain(finite);
                positions
            }
        };
        let mut group = vec![Node3::Style(Directive::Color(Color::of_series(i))), Node3::Style(Directive::PointSize(Size::Points(6.0)))];
        if !styles.is_empty() {
            group.extend(styles[i % styles.len()].iter().cloned().map(Node3::Style));
        }
        let mut cloud = Mesh3D { positions: points, ..Default::default() };
        let heights = column(cloud.positions.iter().map(|p| p[2]));
        coloring.paint(env, &mut cloud, &[heights], None)?;
        if cloud.colors.is_empty() {
            group.push(Node3::Points(cloud.positions));
        } else {
            group.extend(cloud.positions.into_iter().zip(cloud.colors).flat_map(|(p, c)| [Node3::Style(Directive::Color(c)), Node3::Points(vec![p])]));
        }
        nodes.push(Node3::Group(group));
    }
    let mut frame = Frame3 { show_axes: true, box_ratios: Some([1.0, 1.0, 0.6]), ..Default::default() };
    options.frame3(&mut frame)?;
    Ok(Graphic::D3(Graphic3D { nodes, frame }))
}
