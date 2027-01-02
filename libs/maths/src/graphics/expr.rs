//! Pictures to expressions and back.

use crate::syntax::names;
use super::*;
use crate::error::{MathsError, Result};
use crate::expr::numeric::to_real;
use crate::expr::Env;
use crate::num::UnitExpr;

/// The heads that build a picture. A scene that is not complete yet (`graphics(disk(p, 1))` before `p` has a value) stays
/// an expression, with a note of what is missing.
const HEADS: &[(&str, &str)] = &[
    ("Graphics", "graphics(primitives, options): a flat picture"),
    ("Graphics3D", "graphics_3d(primitives, options): a picture in space"),
    ("GraphicsRow", "graphics_row([g, ...]): pictures side by side"),
    ("GraphicsColumn", "graphics_column([g, ...]): pictures on top of each other"),
    ("GraphicsGrid", "graphics_grid([[g, ...], ...]): pictures in rows and columns"),
    ("GeoGraphics", "geo_graphics([geo_marker(...), geo_path(...), ...]): a map"),
    ("Sound", "sound([sound_note(pitch, beats), ...]): music"),
    ("Audio", "audio([[sample, ...], ...], {sample_rate: r}): sampled sound"),
];

pub(super) fn register(r: &mut Registry) {
    macro_rules! build {
        ($($head:literal)*) => {
            $(r.function($head, HEADS.iter().find(|h| h.0 == $head).map_or("", |h| h.1), |env, args| complete(env, Graphic::from_call($head, args)));)*
        };
    }
    build!("Graphics" "Graphics3D" "GraphicsRow" "GraphicsColumn" "GraphicsGrid" "GeoGraphics" "Sound" "Audio");
    r.function("Show", "show(g, h, ..., options): pictures on top of each other, in the frame of the first", |env, args| {
        // Show[{g, h}] is Show[g, h].
        let args: Vec<Expr> = args.iter().flat_map(|a| a.args_of("List").map_or_else(|| vec![a.clone()], <[Expr]>::to_vec)).collect();
        if !args.iter().any(|a| matches!(a, Expr::Graphic(_))) {
            return Ok(None);
        }
        complete(env, show(&args))
    });
}

pub(super) fn complete(env: &mut Env, g: Result<Graphic>) -> Result<Option<Expr>> {
    match g {
        Ok(g) => Ok(Some(g.into())),
        Err(MathsError::Argument(why)) => {
            env.note(why);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn wrong<T>(what: impl Into<String>) -> Result<T> {
    Err(MathsError::Argument(what.into()))
}

pub(super) fn number(e: &Expr) -> Result<f64> {
    to_real(e).ok_or_else(|| MathsError::Argument(format!("`{e}` is not a number")))
}

pub(super) fn point<const N: usize>(e: &Expr) -> Result<[f64; N]> {
    let items = e.items().filter(|i| i.len() == N).ok_or_else(|| MathsError::Argument(format!("`{e}` is not a point with {N} coordinates")))?;
    let mut p = [0.0; N];
    for (x, e) in p.iter_mut().zip(items.iter()) {
        *x = number(e)?;
    }
    Ok(p)
}

pub(super) fn points<const N: usize>(e: &Expr) -> Result<Vec<[f64; N]>> {
    if let Expr::PackedF64(shape, data) = e {
        if shape[..] == [data.len() / N, N] {
            return Ok(data.chunks_exact(N).map(|c| std::array::from_fn(|i| c[i])).collect());
        }
    }
    match e.items() {
        Some(items) => items.iter().map(point).collect(),
        None => wrong(format!("`{e}` is not a list of points")),
    }
}

/// `[x, y]` or a list of such.
fn one_or_more<const N: usize>(e: &Expr) -> Result<Vec<[f64; N]>> {
    let nested = e.items().is_some_and(|i| i.is_empty() || i.iter().all(Expr::is_list));
    if nested { points(e) } else { Ok(vec![point(e)?]) }
}

fn from_point<const N: usize>(p: &[f64; N]) -> Expr {
    Expr::vector(p.to_vec())
}

fn from_points<const N: usize>(p: &[[f64; N]]) -> Expr {
    if p.is_empty() { Expr::list([]) } else { Expr::matrix(N, p.concat()) }
}

pub(super) fn yes(e: &Expr) -> Result<bool> {
    match e {
        Expr::Bool(b) => Ok(*b),
        _ if e.is_sym("Automatic") || e.is_sym("All") => Ok(true),
        _ if e.is_sym("None") => Ok(false),
        _ => wrong(format!("`{e}` is neither true nor false")),
    }
}

fn size(e: &Expr) -> Result<Size> {
    Ok(match e.as_call() {
        Some(("AbsoluteThickness" | "AbsolutePointSize", [x])) => Size::Points(number(x)?),
        _ if e.is_sym("Thick") => Size::Points(2.0),
        _ if e.is_sym("Thin") => Size::Points(0.5),
        _ => Size::Scaled(number(e)?),
    })
}

pub(super) fn color(e: &Expr) -> Result<Color> {
    Color::from_expr(e).ok_or_else(|| MathsError::Argument(format!("`{e}` is not a colour")))
}

/// `None` where `e` is no directive at all.
fn directive(e: &Expr) -> Result<Option<Directive>> {
    if let Some(c) = Color::from_expr(e) {
        return Ok(Some(Directive::Color(c)));
    }
    let paint = |e: &Expr| if e.is_sym("None") { Ok(None) } else { color(e).map(Some) };
    if let Some(s) = e.as_sym() {
        return Ok(match s.name() {
            "Thick" | "Thin" => Some(Directive::Thickness(size(e)?)),
            "Dashed" => Some(Directive::Dashing(vec![0.02, 0.015])),
            "Dotted" => Some(Directive::Dashing(vec![0.0, 0.01])),
            "DotDashed" => Some(Directive::Dashing(vec![0.0, 0.01, 0.02, 0.01])),
            _ => None,
        });
    }
    Ok(match e.as_call() {
        Some(("Opacity", [o])) => Some(Directive::Opacity(number(o)?)),
        Some(("Thickness", [t])) => Some(Directive::Thickness(size(t)?)),
        Some(("AbsoluteThickness", [_])) => Some(Directive::Thickness(size(e)?)),
        Some(("PointSize", [t])) => Some(Directive::PointSize(size(t)?)),
        Some(("AbsolutePointSize", [_])) => Some(Directive::PointSize(size(e)?)),
        Some(("Dashing", [d])) => Some(Directive::Dashing(match d.items() {
            Some(items) => items.iter().map(number).collect::<Result<_>>()?,
            None => vec![number(d)?; 2],
        })),
        Some(("FontSize", [s])) => Some(Directive::FontSize(number(s)?)),
        Some(("EdgeForm", [c])) => Some(Directive::Edge(paint(c)?)),
        Some(("FaceForm", [c])) => Some(Directive::Face(paint(c)?)),
        _ => None,
    })
}

fn from_directive(d: &Directive) -> Expr {
    let size = |relative, absolute, s: &Size| match s {
        Size::Scaled(x) => Expr::call(relative, [Expr::Real(*x)]),
        Size::Points(x) => Expr::call(absolute, [Expr::Real(*x)]),
    };
    let paint = |head, c: &Option<Color>| Expr::call(head, [c.map_or_else(|| Expr::sym("None"), Color::to_expr)]);
    match d {
        Directive::Color(c) => c.to_expr(),
        Directive::Opacity(o) => Expr::call("Opacity", [Expr::Real(*o)]),
        Directive::Thickness(t) => size("Thickness", "AbsoluteThickness", t),
        Directive::PointSize(s) => size("PointSize", "AbsolutePointSize", s),
        Directive::Dashing(d) => Expr::call("Dashing", [Expr::vector(d.clone())]),
        Directive::FontSize(s) => Expr::call("FontSize", [Expr::Real(*s)]),
        Directive::Edge(c) => paint("EdgeForm", c),
        Directive::Face(c) => paint("FaceForm", c),
    }
}

/// What the scenes of points, of points in space and of places have in common: groups and directives.
pub(super) trait Node: Sized {
    fn group(nodes: Vec<Self>) -> Self;
    fn style(d: Directive) -> Self;
    /// The primitive that `head[args]` is, `None` for an unknown head.
    fn primitive(head: &str, args: &[Expr]) -> Result<Option<Self>>;
    fn to_expr(&self) -> Expr;

    fn read(e: &Expr) -> Result<Self> {
        if let Some(items) = e.items() {
            return Ok(Self::group(items.iter().map(Self::read).collect::<Result<_>>()?));
        }
        if let Some(d) = directive(e)? {
            return Ok(Self::style(d));
        }
        if let Some((head, args)) = e.as_call() {
            if head == "Style" && !args.is_empty() {
                let mut nodes = args[1..].iter().map(Self::read).collect::<Result<Vec<_>>>()?;
                nodes.push(Self::read(&args[0])?);
                return Ok(Self::group(nodes));
            }
            if let Some(node) = Self::primitive(head, args)? {
                return Ok(node);
            }
        }
        wrong(format!("`{e}` is no part of a picture"))
    }

    /// The parts of a picture: a list's elements, or one alone.
    fn read_all(e: &Expr) -> Result<Vec<Self>> {
        match e.items() {
            Some(items) => items.iter().map(Self::read).collect(),
            None => Ok(vec![Self::read(e)?]),
        }
    }
}

fn from_nodes<N: Node>(nodes: &[N]) -> Expr {
    Expr::list(nodes.iter().map(N::to_expr).collect::<Vec<_>>())
}

/// A line, or a group of lines from a list of lists of points.
fn lines<N: Node, const D: usize>(e: &Expr, one: fn(Vec<[f64; D]>) -> N) -> Result<N> {
    let many = e.items().is_some_and(|l| l.first().and_then(|p| p.items().map(|p| p.first().is_some_and(Expr::is_list))) == Some(true));
    if !many {
        return Ok(one(points(e)?));
    }
    Ok(N::group(e.items().unwrap_or_default().iter().map(|l| points(l).map(one)).collect::<Result<_>>()?))
}

fn label<const N: usize>(args: &[Expr]) -> Result<Label<[f64; N]>> {
    match args {
        [content, at, rest @ ..] if rest.len() <= 1 => Ok(Label { content: content.clone(), at: point(at)?, anchor: rest.first().map_or(Ok([0.0; 2]), point)? }),
        _ => wrong("text(content, point, anchor)"),
    }
}

fn from_label<const N: usize>(l: &Label<[f64; N]>) -> Expr {
    let mut args = vec![l.content.clone(), from_point(&l.at)];
    if l.anchor != [0.0; 2] {
        args.push(from_point(&l.anchor));
    }
    Expr::call("Text", args)
}

fn round(args: &[Expr]) -> Result<Round> {
    let center = args.first().map_or(Ok([0.0; 2]), point)?;
    let radii = match args.get(1) {
        Some(r) if r.is_list() => point(r)?,
        Some(r) => [number(r)?; 2],
        None => [1.0; 2],
    };
    Ok(Round { center, radii, arc: args.get(2).map(point).transpose()? })
}

fn from_round(head: &str, c: &Round) -> Expr {
    let radii = if c.radii[0] == c.radii[1] { Expr::Real(c.radii[0]) } else { from_point(&c.radii) };
    let mut args = vec![from_point(&c.center), radii];
    args.extend(c.arc.as_ref().map(from_point));
    Expr::call(head, args)
}

fn gap(e: &Expr) -> Result<Gap> {
    Ok(match e.as_call() {
        Some(("Hole", [at])) => Gap::Hole { at: point(at)? },
        Some(("Filled", [at])) => Gap::Filled { at: point(at)? },
        Some(("Jump", [x, left, right])) => Gap::Jump { x: number(x)?, left: number(left)?, right: number(right)? },
        Some(("Pole", [x])) => Gap::Pole { x: number(x)? },
        _ => return wrong(format!("`{e}` is no gap of a curve")),
    })
}

fn from_gap(g: &Gap) -> Expr {
    match g {
        Gap::Hole { at } => Expr::call("Hole", [from_point(at)]),
        Gap::Filled { at } => Expr::call("Filled", [from_point(at)]),
        Gap::Jump { x, left, right } => Expr::call("Jump", [*x, *left, *right].map(Expr::Real)),
        Gap::Pole { x } => Expr::call("Pole", [Expr::Real(*x)]),
    }
}

impl Node for Node2 {
    fn group(nodes: Vec<Self>) -> Self {
        Node2::Group(nodes)
    }

    fn style(d: Directive) -> Self {
        Node2::Style(d)
    }

    fn primitive(head: &str, args: &[Expr]) -> Result<Option<Self>> {
        Ok(Some(match (head, args) {
            ("Point", [p]) => Node2::Points(one_or_more(p)?),
            ("Line", [p]) => lines(p, Node2::Line)?,
            ("Arrow", [p]) => lines(p, Node2::Arrow)?,
            ("Polygon", [p]) => lines(p, Node2::Polygon)?,
            ("Triangle", [p]) => Node2::Polygon(points(p)?),
            ("BezierCurve", [p]) => Node2::Bezier(points(p)?),
            ("Circle", _) if args.len() <= 3 => Node2::Circle(round(args)?),
            ("Disk", _) if args.len() <= 3 => Node2::Disk(round(args)?),
            ("Rectangle", _) if args.len() <= 2 => {
                let min = args.first().map_or(Ok([0.0; 2]), point)?;
                Node2::Rectangle { min, max: args.get(1).map_or(Ok([min[0] + 1.0, min[1] + 1.0]), point)? }
            }
            ("Text", _) => Node2::Text(label(args)?),
            ("Locator", [at]) => Node2::Locator(Locator { name: None, at: point(at)? }),
            ("Locator", [Expr::Str(name), at]) => Node2::Locator(Locator { name: Some(name.clone()), at: point(at)? }),
            ("CurveRun", [segs, gaps]) => Node2::Curve(CurveRun {
                segs: segs.items().unwrap_or_default().iter().map(|s| match s.args_of("Line") {
                    Some([p]) => Ok(Seg { points: points(p)? }),
                    _ => wrong(format!("`{s}` is no line of a curve")),
                }).collect::<Result<_>>()?,
                gaps: gaps.items().unwrap_or_default().iter().map(gap).collect::<Result<_>>()?,
            }),
            ("Raster", [rows, corners, range, colors]) => {
                let (columns, values) = matrix(rows)?;
                let corners = points::<2>(corners)?;
                let [min, max] = corners[..] else { return wrong("a raster lies between two corners") };
                Node2::Raster(Raster { columns, values: values.into(), min, max, range: point(range)?, colors: color_map(colors)? })
            }
            ("RgbaRaster", [rows, corners]) => {
                let (columns, values) = matrix(rows)?;
                let corners = points::<2>(corners)?;
                let [min, max] = corners[..] else { return wrong("a raster lies between two corners") };
                Node2::RgbaRaster(RgbaRaster { columns, pixels: values.iter().flat_map(|v| (*v as u32).to_be_bytes()).collect(), min, max })
            }
            ("Inset", [Expr::Graphic(graphic), rest @ ..]) if rest.len() <= 2 => Node2::Inset {
                graphic: graphic.clone(),
                at: rest.first().map_or(Ok([0.0; 2]), point)?,
                size: match rest.get(1) {
                    Some(s) if s.is_list() => Some(point(s)?),
                    Some(s) => Some([number(s)?; 2]),
                    None => None,
                },
            },
            // Anything else set into a picture is typeset there.
            ("Inset", [content, at]) => Node2::Text(Label { content: content.clone(), at: point(at)?, anchor: [0.0; 2] }),
            _ => return Ok(None),
        }))
    }

    fn to_expr(&self) -> Expr {
        match self {
            Node2::Group(nodes) => from_nodes(nodes),
            Node2::Style(d) => from_directive(d),
            Node2::Points(p) => Expr::call("Point", [if let [p] = &p[..] { from_point(p) } else { from_points(p) }]),
            Node2::Line(p) => Expr::call("Line", [from_points(p)]),
            Node2::Arrow(p) => Expr::call("Arrow", [from_points(p)]),
            Node2::Polygon(p) => Expr::call("Polygon", [from_points(p)]),
            Node2::Bezier(p) => Expr::call("BezierCurve", [from_points(p)]),
            Node2::Circle(c) => from_round("Circle", c),
            Node2::Disk(c) => from_round("Disk", c),
            Node2::Rectangle { min, max } => Expr::call("Rectangle", [from_point(min), from_point(max)]),
            Node2::Text(l) => from_label(l),
            Node2::Locator(l) => Expr::call("Locator", l.name.iter().map(|n| Expr::Str(n.clone())).chain([from_point(&l.at)]).collect::<Vec<_>>()),
            Node2::Curve(run) => Expr::call("CurveRun", [
                Expr::list(run.segs.iter().map(|s| Expr::call("Line", [from_points(&s.points)])).collect::<Vec<_>>()),
                Expr::list(run.gaps.iter().map(from_gap).collect::<Vec<_>>()),
            ]),
            Node2::Raster(r) => Expr::call("Raster", [
                if r.values.is_empty() { Expr::list([]) } else { Expr::matrix(r.columns, r.values.to_vec()) },
                from_points(&[r.min, r.max]),
                from_point(&r.range),
                r.colors.to_expr(),
            ]),
            // A cell is one number: 0xRRGGBBAA.
            Node2::RgbaRaster(r) => {
                let cells: Vec<i64> = r.pixels.chunks_exact(4).map(|c| i64::from(u32::from_be_bytes([c[0], c[1], c[2], c[3]]))).collect();
                let rows = cells.len() / r.columns.max(1);
                Expr::call("RgbaRaster", [Expr::PackedI64([rows, r.columns].into(), cells.into()), from_points(&[r.min, r.max])])
            }
            Node2::Inset { graphic, at, size } => {
                Expr::call("Inset", [Expr::Graphic(graphic.clone()), from_point(at)].into_iter().chain(size.as_ref().map(from_point)).collect::<Vec<_>>())
            }
        }
    }
}

fn color_map(e: &Expr) -> Result<ColorMap> {
    ColorMap::from_expr(e).ok_or_else(|| MathsError::Argument(format!("`{e}` is no colour map")))
}

/// Rows of numbers of one length: how many in a row, and all of them.
pub(super) fn matrix(e: &Expr) -> Result<(usize, Vec<f64>)> {
    if let Expr::PackedF64(shape, data) = e {
        if let [_, columns] = shape[..] {
            return Ok((columns, data.to_vec()));
        }
    }
    if let Expr::PackedI64(shape, data) = e {
        if let [_, columns] = shape[..] {
            return Ok((columns, data.iter().map(|n| *n as f64).collect()));
        }
    }
    let rows = e.items().ok_or_else(|| MathsError::Argument(format!("`{e}` is not rows of numbers")))?;
    let rows = rows.iter().map(|r| r.items().unwrap_or_default().iter().map(number).collect::<Result<Vec<_>>>()).collect::<Result<Vec<_>>>()?;
    let columns = rows.first().map_or(0, Vec::len);
    if rows.iter().any(|r| r.len() != columns) {
        return wrong("the rows differ in length");
    }
    Ok((columns, rows.concat()))
}

impl Node for Node3 {
    fn group(nodes: Vec<Self>) -> Self {
        Node3::Group(nodes)
    }

    fn style(d: Directive) -> Self {
        Node3::Style(d)
    }

    fn primitive(head: &str, args: &[Expr]) -> Result<Option<Self>> {
        let ends = |e: &Expr| match points::<3>(e)?[..] {
            [from, to] => Ok((from, to)),
            _ => wrong(format!("`{e}` is not two points")),
        };
        let radius = |i: usize| args.get(i).map_or(Ok(1.0), number);
        Ok(Some(match (head, args) {
            ("Point", [p]) => Node3::Points(one_or_more(p)?),
            ("Line", [p]) => lines(p, Node3::Line)?,
            ("Arrow", [p]) => lines(p, Node3::Arrow)?,
            ("Polygon", [p]) => lines(p, Node3::Polygon)?,
            ("Sphere" | "Ball", [] | [_] | [_, _]) => match args.first() {
                None => Node3::Sphere { center: [0.0; 3], radius: 1.0 },
                Some(p) => {
                    let radius = radius(1)?;
                    let mut all: Vec<Node3> = one_or_more(p)?.into_iter().map(|center| Node3::Sphere { center, radius }).collect();
                    if all.len() == 1 { all.remove(0) } else { Node3::Group(all) }
                }
            },
            ("Cuboid" | "Cube", [] | [_] | [_, _]) => {
                let min = args.first().map_or(Ok([0.0; 3]), point)?;
                Node3::Cuboid { min, max: args.get(1).map_or(Ok(min.map(|x| x + 1.0)), point)? }
            }
            ("Cylinder", [p] | [p, _]) => {
                let (from, to) = ends(p)?;
                Node3::Cylinder { from, to, radius: radius(1)? }
            }
            ("Cone", [p] | [p, _]) => {
                let (from, to) = ends(p)?;
                Node3::Cone { from, to, radius: radius(1)? }
            }
            ("Tube", [p] | [p, _]) => Node3::Tube { path: points(p)?, radius: args.get(1).map_or(Ok(0.05), number)? },
            ("Text", _) => Node3::Text(label(args)?),
            ("Mesh", [positions, triangles, normals, colors, lines]) => Node3::Mesh(mesh(positions, triangles, normals, colors, lines)?.into()),
            _ => return Ok(None),
        }))
    }

    fn to_expr(&self) -> Expr {
        let ends = |head, a: &Point3, b: &Point3, r: f64| Expr::call(head, [from_points(&[*a, *b]), Expr::Real(r)]);
        match self {
            Node3::Group(nodes) => from_nodes(nodes),
            Node3::Style(d) => from_directive(d),
            Node3::Points(p) => Expr::call("Point", [if let [p] = &p[..] { from_point(p) } else { from_points(p) }]),
            Node3::Line(p) => Expr::call("Line", [from_points(p)]),
            Node3::Arrow(p) => Expr::call("Arrow", [from_points(p)]),
            Node3::Polygon(p) => Expr::call("Polygon", [from_points(p)]),
            Node3::Sphere { center, radius } => Expr::call("Sphere", [from_point(center), Expr::Real(*radius)]),
            Node3::Cuboid { min, max } => Expr::call("Cuboid", [from_point(min), from_point(max)]),
            Node3::Cylinder { from, to, radius } => ends("Cylinder", from, to, *radius),
            Node3::Cone { from, to, radius } => ends("Cone", from, to, *radius),
            Node3::Tube { path, radius } => Expr::call("Tube", [from_points(path), Expr::Real(*radius)]),
            Node3::Text(l) => from_label(l),
            Node3::Mesh(m) => {
                let index = |i: &u32| Expr::int(i64::from(*i));
                Expr::call("Mesh", [
                    from_points(&m.positions),
                    if m.triangles.is_empty() { Expr::list([]) } else { Expr::PackedI64([m.triangles.len(), 3].into(), m.triangles.iter().flatten().map(|i| i64::from(*i)).collect()) },
                    from_points(&m.normals),
                    Expr::list(m.colors.iter().map(|c| c.to_expr()).collect::<Vec<_>>()),
                    Expr::list(m.lines.iter().map(|l| Expr::list(l.iter().map(index).collect::<Vec<_>>())).collect::<Vec<_>>()),
                ])
            }
        }
    }
}

fn mesh(positions: &Expr, triangles: &Expr, normals: &Expr, colors: &Expr, lines: &Expr) -> Result<Mesh3D> {
    let positions = points(positions)?;
    let index = |e: &Expr| match e.as_i64() {
        Some(i) if i >= 0 && (i as usize) < positions.len() => Ok(i as u32),
        _ => wrong(format!("`{e}` is no position of the mesh")),
    };
    let row = |e: &Expr| e.items().unwrap_or_default().iter().map(index).collect::<Result<Vec<u32>>>();
    let triangles = triangles.items().unwrap_or_default().iter().map(|t| row(t)?.try_into().or_else(|_| wrong("a triangle has three corners"))).collect::<Result<_>>()?;
    let lines = lines.items().unwrap_or_default().iter().map(row).collect::<Result<_>>()?;
    let normals = points(normals)?;
    let colors = colors.items().unwrap_or_default().iter().map(color).collect::<Result<Vec<_>>>()?;
    if !normals.is_empty() && normals.len() != positions.len() || !colors.is_empty() && colors.len() != positions.len() {
        return wrong("a mesh has a normal and a colour for each position, or none");
    }
    Ok(Mesh3D { positions, normals, colors, triangles, lines })
}

pub(super) fn geo_point(e: &Expr) -> Result<GeoPoint> {
    let [latitude, longitude] = match e.args_of("GeoPosition") {
        Some([p]) => point(p)?,
        _ => point(e)?,
    };
    if !(-90.0..=90.0).contains(&latitude) || !longitude.is_finite() {
        return wrong(format!("`{e}` is no place on the Earth"));
    }
    Ok(GeoPoint { latitude, longitude })
}

fn from_geo_point(p: &GeoPoint) -> Expr {
    Expr::call("GeoPosition", [Expr::vector(vec![p.latitude, p.longitude])])
}

impl Node for GeoNode {
    fn group(nodes: Vec<Self>) -> Self {
        GeoNode::Group(nodes)
    }

    fn style(d: Directive) -> Self {
        GeoNode::Style(d)
    }

    fn primitive(head: &str, args: &[Expr]) -> Result<Option<Self>> {
        let places = |e: &Expr| e.items().unwrap_or_default().iter().map(geo_point).collect::<Result<Vec<_>>>();
        Ok(Some(match (head, args) {
            ("GeoMarker", [at] | [at, _]) => GeoNode::Marker { at: geo_point(at)?, label: args.get(1).cloned() },
            ("GeoPath", [p]) => GeoNode::Path(places(p)?),
            ("Polygon" | "GeoPolygon", [p]) => GeoNode::Polygon(places(p)?),
            ("GeoPosition", [_]) => GeoNode::Marker { at: geo_point(&Expr::call(head, args.to_vec()))?, label: None },
            ("GeoDisk", [center, radius]) => {
                let metres = match (radius, UnitExpr::named("m")) {
                    (Expr::Quantity(q), Some(m)) => crate::num::convert(q, &m)?.value.to_f64(),
                    _ => number(radius)?,
                };
                GeoNode::Disk { center: geo_point(center)?, radius: metres }
            }
            _ => return Ok(None),
        }))
    }

    fn to_expr(&self) -> Expr {
        let places = |p: &[GeoPoint]| Expr::list(p.iter().map(from_geo_point).collect::<Vec<_>>());
        match self {
            GeoNode::Group(nodes) => from_nodes(nodes),
            GeoNode::Style(d) => from_directive(d),
            GeoNode::Marker { at, label } => Expr::call("GeoMarker", [from_geo_point(at)].into_iter().chain(label.clone()).collect::<Vec<_>>()),
            GeoNode::Path(p) => Expr::call("GeoPath", [places(p)]),
            GeoNode::Polygon(p) => Expr::call("Polygon", [places(p)]),
            GeoNode::Disk { center, radius } => Expr::call("GeoDisk", [from_geo_point(center), Expr::Real(*radius)]),
        }
    }
}

/// The options among arguments, those in lists too.
pub(super) fn options(args: &[Expr]) -> Result<Vec<(&'static str, Expr)>> {
    let mut out = Vec::new();
    for a in args {
        match a.as_call() {
            Some(("Rule", [Expr::Sym(name), value])) => out.push((name.name(), value.clone())),
            Some(("List", items)) => out.extend(options(items)?),
            _ => return wrong(format!("`{a}` is no option")),
        }
    }
    Ok(out)
}

/// A style as an option gives it: a directive or a list of them.
pub(super) fn style(e: &Expr) -> Result<Vec<Directive>> {
    let one = |e: &Expr| directive(e)?.ok_or_else(|| MathsError::Argument(format!("`{e}` is no style")));
    match (e.items(), e.args_of("Directive")) {
        (Some(items), _) => items.iter().map(one).collect(),
        (_, Some(items)) => items.iter().map(one).collect(),
        _ => Ok(vec![one(e)?]),
    }
}

fn unknown_option<T>(name: &str) -> Result<T> {
    wrong(format!("`{}` is no option here", names::of_head(name)))
}

fn range(e: &Expr) -> Result<Option<[f64; 2]>> {
    if e.is_sym("All") || e.is_sym("Automatic") {
        return Ok(None);
    }
    let [lo, hi] = if e.is_list() { point(e)? } else { number(e).map(|r| [-r, r])? };
    if lo < hi { Ok(Some([lo, hi])) } else { wrong(format!("the range `{e}` is empty")) }
}

fn set_ranges(axes: &mut [&mut Axis], e: &Expr) -> Result<()> {
    let nested = e.items().filter(|i| i.len() == axes.len() && i.iter().any(|r| r.is_list() || r.is_sym("All") || r.is_sym("Automatic")));
    match nested {
        Some(each) => {
            for (axis, e) in axes.iter_mut().zip(each.iter()) {
                axis.range = range(e)?;
            }
        }
        // One range is of the values: the last axis.
        None if e.is_list() => {
            if let Some(last) = axes.last_mut() {
                last.range = range(e)?;
            }
        }
        None => {
            let all = range(e)?;
            axes.iter_mut().for_each(|a| a.range = all);
        }
    }
    Ok(())
}

/// `[x, ...]` or `[[x, label], ...]` for an axis, `None` for a bare one, `Automatic` for round numbers.
fn ticks(e: &Expr) -> Result<Option<Vec<(f64, Expr)>>> {
    if e.is_sym("Automatic") || e.is_sym("All") {
        return Ok(None);
    }
    if e.is_sym("None") {
        return Ok(Some(Vec::new()));
    }
    let marks = e.items().ok_or_else(|| MathsError::Argument(format!("`{e}` are no ticks")))?;
    Ok(Some(marks.iter().map(|m| match m.items().as_deref() {
        Some([at, label]) => Ok((number(at)?, label.clone())),
        _ => Ok((number(m)?, m.clone())),
    }).collect::<Result<_>>()?))
}

fn set_ticks(axes: &mut [&mut Axis], e: &Expr) -> Result<()> {
    match e.items() {
        Some(each) if each.len() == axes.len() => {
            for (axis, e) in axes.iter_mut().zip(each.iter()) {
                axis.ticks = ticks(e)?;
            }
        }
        Some(_) => return wrong("Ticks takes a list of marks for each axis"),
        None => {
            let all = ticks(e)?;
            axes.iter_mut().for_each(|a| a.ticks.clone_from(&all));
        }
    }
    Ok(())
}

fn from_ticks(a: &Axis) -> Expr {
    match &a.ticks {
        None => Expr::sym("Automatic"),
        Some(marks) if marks.is_empty() => Expr::sym("None"),
        Some(marks) => Expr::list(marks.iter().map(|(at, label)| Expr::list([Expr::Real(*at), label.clone()])).collect::<Vec<_>>()),
    }
}

fn set_labels(axes: &mut [&mut Axis], e: &Expr) {
    let given = |e: &Expr| (!e.is_sym("None")).then(|| e.clone());
    match e.items() {
        Some(labels) => axes.iter_mut().zip(labels.iter()).for_each(|(a, l)| a.label = given(l)),
        None => {
            if let Some(last) = axes.last_mut() {
                last.label = given(e);
            }
        }
    }
}

fn set_scales(axes: &mut [&mut Axis], e: &Expr) -> Result<()> {
    let one = |e: &Expr| match e {
        Expr::Str(s) if &**s == "Log" => Ok(AxisScale::Log),
        _ if e.is_sym("None") || e.is_sym("Automatic") => Ok(AxisScale::Linear),
        _ => wrong(format!("`{e}` is no scale: \"Log\" or None")),
    };
    match e.items() {
        Some(scales) => {
            for (a, s) in axes.iter_mut().zip(scales.iter()) {
                a.scale = one(s)?;
            }
        }
        None => {
            if let Some(last) = axes.last_mut() {
                last.scale = one(e)?;
            }
        }
    }
    Ok(())
}

fn from_axes(axes: &[&Axis], out: &mut Vec<Expr>) {
    let mut option = |name, present: fn(&Axis) -> bool, value: fn(&Axis) -> Expr| {
        if axes.iter().any(|a| present(a)) {
            out.push(Expr::rule(Expr::sym(name), Expr::list(axes.iter().map(|a| value(a)).collect::<Vec<_>>())));
        }
    };
    option("PlotRange", |a| a.range.is_some(), |a| a.range.map_or_else(|| Expr::sym("Automatic"), |r| from_point(&r)));
    option("AxesLabel", |a| a.label.is_some(), |a| a.label.clone().unwrap_or_else(|| Expr::sym("None")));
    option("Ticks", |a| a.ticks.is_some(), from_ticks);
    option("ScalingFunctions", |a| a.scale == AxisScale::Log, |a| if a.scale == AxisScale::Log { Expr::string("Log") } else { Expr::sym("None") });
}

impl Frame2 {
    /// Sets an option of `Graphics` or of a plot; `false` if it has no such option.
    pub fn set(&mut self, name: &str, value: &Expr) -> Result<bool> {
        let axes = &mut [&mut self.x, &mut self.y];
        match name {
            "PlotRange" => set_ranges(axes, value)?,
            "AxesLabel" => set_labels(axes, value),
            "ScalingFunctions" => set_scales(axes, value)?,
            "Ticks" | "FrameTicks" => set_ticks(axes, value)?,
            "AspectRatio" => self.aspect = if value.is_sym("Automatic") { Aspect::Equal } else { Aspect::Ratio(number(value)?) },
            "Axes" => self.axes = yes(value)?,
            "Frame" => self.frame = yes(value)?,
            "GridLines" => self.grid = yes(value)?,
            "PlotLabel" => self.title = (!value.is_sym("None")).then(|| value.clone()),
            "Background" => self.background = Some(color(value)?),
            "PlotLegends" => self.legend = value.items().map_or_else(Vec::new, |i| i.into_owned()),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn options(&self, out: &mut Vec<Expr>) {
        from_axes(&[&self.x, &self.y], out);
        let mut option = |name, value: Option<Expr>| out.extend(value.map(|v| Expr::rule(Expr::sym(name), v)));
        option("AspectRatio", if let Aspect::Ratio(r) = self.aspect { Some(Expr::Real(r)) } else { None });
        option("Axes", self.axes.then_some(Expr::Bool(true)));
        option("Frame", self.frame.then_some(Expr::Bool(true)));
        option("GridLines", self.grid.then_some(Expr::sym("Automatic")));
        option("PlotLabel", self.title.clone());
        option("Background", self.background.map(Color::to_expr));
        option("PlotLegends", (!self.legend.is_empty()).then(|| Expr::list(self.legend.clone())));
    }
}

impl Frame3 {
    /// Sets an option of `Graphics3D` or of a plot in space; `false` if it has no such option.
    pub fn set(&mut self, name: &str, value: &Expr) -> Result<bool> {
        let [x, y, z] = &mut self.axes;
        let axes = &mut [x, y, z];
        match name {
            "PlotRange" => set_ranges(axes, value)?,
            "AxesLabel" => set_labels(axes, value),
            "ScalingFunctions" => set_scales(axes, value)?,
            "Ticks" => set_ticks(axes, value)?,
            "BoxRatios" => self.box_ratios = if value.is_sym("Automatic") { None } else { Some(point(value)?) },
            "ViewPoint" => self.view_point = point(value)?,
            "ViewVertical" => self.view_up = point(value)?,
            "Boxed" => self.boxed = yes(value)?,
            "Axes" => self.show_axes = yes(value)?,
            "PlotLabel" => self.title = (!value.is_sym("None")).then(|| value.clone()),
            "Background" => self.background = Some(color(value)?),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn options(&self, out: &mut Vec<Expr>) {
        let usual = Frame3::default();
        from_axes(&self.axes.each_ref(), out);
        let mut option = |name, value: Option<Expr>| out.extend(value.map(|v| Expr::rule(Expr::sym(name), v)));
        option("BoxRatios", self.box_ratios.as_ref().map(from_point));
        option("ViewPoint", (self.view_point != usual.view_point).then(|| from_point(&self.view_point)));
        option("ViewVertical", (self.view_up != usual.view_up).then(|| from_point(&self.view_up)));
        option("Boxed", (!self.boxed).then_some(Expr::Bool(false)));
        option("Axes", self.show_axes.then_some(Expr::Bool(true)));
        option("PlotLabel", self.title.clone());
        option("Background", self.background.map(Color::to_expr));
    }
}

fn cell(e: &Expr) -> Cell {
    match e {
        Expr::Graphic(g) => Cell::Graphic(g.clone()),
        _ if e.is_sym("Null") => Cell::Empty,
        _ => Cell::Value(e.clone()),
    }
}

fn from_cell(c: &Cell) -> Expr {
    match c {
        Cell::Graphic(g) => Expr::Graphic(g.clone()),
        Cell::Value(e) => e.clone(),
        Cell::Empty => Expr::sym("Null"),
    }
}

fn grid(columns: usize, cells: Vec<Cell>, rest: &[Expr]) -> Result<Graphic> {
    let mut g = GraphicGrid { columns: columns.max(1), cells, title: None, framed: false };
    for (name, value) in options(rest)? {
        match name {
            "PlotLabel" => g.title = Some(value),
            "Frame" => g.framed = yes(&value)?,
            _ => return unknown_option(name),
        }
    }
    Ok(Graphic::Grid(g))
}

/// Semitones from middle C: a whole number, or a name such as `"F#3"` (`"C4"` is middle C).
fn pitch(e: &Expr) -> Option<i32> {
    if let Expr::Str(name) = e {
        let mut rest = name.chars();
        let step = match rest.next()? {
            'C' => 0,
            'D' => 2,
            'E' => 4,
            'F' => 5,
            'G' => 7,
            'A' => 9,
            'B' => 11,
            _ => return None,
        };
        let rest = rest.as_str();
        let octave = rest.trim_start_matches(['#', 'b', '♯', '♭']);
        let bend: i32 = rest[..rest.len() - octave.len()].chars().map(|c| if matches!(c, '#' | '♯') { 1 } else { -1 }).sum();
        let octave: i32 = if octave.is_empty() { 4 } else { octave.parse().ok()? };
        return octave.checked_sub(4)?.checked_mul(12)?.checked_add(step + bend);
    }
    let n = e.as_i64().or_else(|| to_real(e).filter(|x| x.fract() == 0.0).map(|x| x as i64))?;
    i32::try_from(n).ok()
}

/// Notes one after the other unless they say when.
fn notes(e: &Expr) -> Result<Vec<Note>> {
    let mut now = 0.0;
    let items = e.items().unwrap_or_else(|| vec![e.clone()].into());
    items.iter().map(|item| {
        let Some([given, rest @ ..]) = item.args_of("SoundNote") else { return wrong(format!("`{item}` is no SoundNote")) };
        let pitches = match given.items() {
            Some(chord) => chord.iter().map(pitch).collect(),
            None if given.is_sym("None") => Some(Vec::new()),
            None => pitch(given).map(|p| vec![p]),
        };
        let Some(pitches) = pitches else { return wrong(format!("`{given}` is no pitch: semitones from middle C, a name such as \"C4\", a list of them, or None")) };
        let (start, beats) = match rest.first() {
            Some(e) if e.is_list() => point::<2>(e).map(|[from, to]| (from, to - from))?,
            Some(e) => (now, number(e)?),
            None => (now, 1.0),
        };
        if !(beats >= 0.0) || !start.is_finite() {
            return wrong(format!("`{item}` ends before it starts"));
        }
        now = start + beats;
        let loudness = rest.get(1).map_or(Ok(0.8), number)?;
        let voice = rest.get(2).map_or(Some(0), |v| v.as_i64().and_then(|v| u16::try_from(v).ok()));
        Ok(Note { pitches, start, beats, loudness, voice: voice.ok_or_else(|| MathsError::Argument("a voice is a number from 0".into()))? })
    }).collect()
}

pub(super) fn set_geo(g: &mut GeoGraphic, name: &str, value: Expr) -> Result<()> {
    match name {
        "GeoRange" if value.is_sym("Automatic") || value.is_sym("All") => g.range = None,
        "GeoRange" => {
            let corners = value.items().unwrap_or_default().iter().map(geo_point).collect::<Result<Vec<_>>>()?;
            g.range = Some(corners.try_into().or_else(|_| wrong("geo_range is [south west corner, north east corner]"))?);
        }
        "PlotLabel" => g.title = Some(value),
        _ => return unknown_option(name),
    }
    Ok(())
}

/// Makes a range that is set show another picture too.
fn widen(axis: &mut Axis, to: Option<[f64; 2]>) {
    if let (Some(range), Some(to)) = (&mut axis.range, to) {
        *range = [range[0].min(to[0]), range[1].max(to[1])];
    }
}

fn show(args: &[Expr]) -> Result<Graphic> {
    let split = args.iter().position(|a| matches!(a.as_call(), Some(("Rule", _)))).unwrap_or(args.len());
    let mut pictures = args[..split].iter().map(|a| match a {
        Expr::Graphic(g) => Ok((**g).clone()),
        _ => wrong(format!("`{a}` is no picture")),
    });
    let Some(first) = pictures.next() else { return wrong("show(g, ...) takes pictures") };
    let rest = pictures.collect::<Result<Vec<_>>>()?;
    // Each picture's directives end with it.
    fn together<N: Node + Clone>(all: Vec<Vec<N>>) -> Vec<N> {
        if all.len() == 1 { all.concat() } else { all.into_iter().map(N::group).collect() }
    }
    let mixed = || wrong("Show combines flat pictures, pictures in space or maps, each with its own kind");
    let set = options(&args[split..])?;
    match first? {
        Graphic::D2(mut g) => {
            let mut all = vec![std::mem::take(&mut g.nodes)];
            for other in rest {
                let Graphic::D2(o) = other else { return mixed() };
                // Ranges found for one picture widen to show the others.
                let content = o.bounds();
                for (i, (mine, its)) in [(&mut g.frame.x, &o.frame.x), (&mut g.frame.y, &o.frame.y)].into_iter().enumerate() {
                    widen(mine, its.range.or(content.range(i)));
                }
                g.frame.legend.extend(o.frame.legend.iter().cloned());
                all.push(o.nodes);
            }
            g.nodes = together(all);
            for (name, value) in set {
                if !g.frame.set(name, &value)? {
                    return unknown_option(name);
                }
            }
            Ok(Graphic::D2(g))
        }
        Graphic::D3(mut g) => {
            let mut all = vec![std::mem::take(&mut g.nodes)];
            for other in rest {
                let Graphic::D3(o) = other else { return mixed() };
                let content = o.bounds();
                for (i, (mine, its)) in g.frame.axes.iter_mut().zip(&o.frame.axes).enumerate() {
                    widen(mine, its.range.or(content.range(i)));
                }
                all.push(o.nodes);
            }
            g.nodes = together(all);
            for (name, value) in set {
                if !g.frame.set(name, &value)? {
                    return unknown_option(name);
                }
            }
            Ok(Graphic::D3(g))
        }
        Graphic::Geo(mut g) => {
            let mut all = vec![std::mem::take(&mut g.nodes)];
            for other in rest {
                let Graphic::Geo(o) = other else { return mixed() };
                // A map's own corners hold only for its own content.
                g.range = None;
                all.push(o.nodes);
            }
            g.nodes = together(all);
            for (name, value) in set {
                set_geo(&mut g, name, value)?;
            }
            Ok(Graphic::Geo(g))
        }
        other if rest.is_empty() && set.is_empty() => Ok(other),
        _ => mixed(),
    }
}

impl Graphic {
    /// The picture an expression such as `graphics([red, disk()])` writes. Fails on anything that is no finished picture.
    pub fn from_expr(e: &Expr) -> Result<Graphic> {
        match (e, e.as_call()) {
            (Expr::Graphic(g), _) => Ok((**g).clone()),
            (_, Some((head, args))) => Graphic::from_call(head, args),
            _ => wrong(format!("`{e}` is no picture")),
        }
    }

    fn from_call(head: &str, args: &[Expr]) -> Result<Graphic> {
        let Some((content, rest)) = args.split_first() else { return wrong(format!("{} takes its content", names::of_head(head))) };
        let items = || content.items().ok_or_else(|| MathsError::Argument(format!("{} takes a list", names::of_head(head))));
        Ok(match head {
            "Graphics" => {
                let mut g = Graphic2D { nodes: Node2::read_all(content)?, frame: Frame2::default() };
                for (name, value) in options(rest)? {
                    if !g.frame.set(name, &value)? {
                        return unknown_option(name);
                    }
                }
                Graphic::D2(g)
            }
            "Graphics3D" => {
                let mut g = Graphic3D { nodes: Node3::read_all(content)?, frame: Frame3::default() };
                for (name, value) in options(rest)? {
                    if !g.frame.set(name, &value)? {
                        return unknown_option(name);
                    }
                }
                Graphic::D3(g)
            }
            "GraphicsRow" => {
                let cells: Vec<Cell> = items()?.iter().map(cell).collect();
                grid(cells.len(), cells, rest)?
            }
            "GraphicsColumn" => grid(1, items()?.iter().map(cell).collect(), rest)?,
            "GraphicsGrid" => {
                let rows: Vec<Vec<Cell>> = items()?.iter().map(|r| r.items().unwrap_or_else(|| vec![r.clone()].into()).iter().map(cell).collect()).collect();
                let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
                let cells = rows.into_iter().flat_map(|mut r| {
                    r.resize(columns, Cell::Empty);
                    r
                });
                grid(columns, cells.collect(), rest)?
            }
            "GeoGraphics" => {
                let mut g = GeoGraphic { nodes: GeoNode::read_all(content)?, ..Default::default() };
                for (name, value) in options(rest)? {
                    set_geo(&mut g, name, value)?;
                }
                Graphic::Geo(g)
            }
            "Sound" => {
                let mut g = ScoreGraphic { notes: notes(content)?, tempo: 120.0 };
                for (name, value) in options(rest)? {
                    match name {
                        "Tempo" => g.tempo = number(&value)?,
                        _ => return unknown_option(name),
                    }
                }
                Graphic::Score(g)
            }
            "Audio" => {
                let mut g = AudioGraphic { rate: 44100.0, channels: Vec::new(), view: AudioView::Waveform };
                let (samples, values) = matrix(content)?;
                if samples > 0 {
                    g.channels = values.chunks_exact(samples).map(Arc::from).collect();
                }
                for (name, value) in options(rest)? {
                    match (name, &value) {
                        ("SampleRate", _) => g.rate = number(&value)?,
                        ("View", Expr::Str(v)) if &**v == "Waveform" => g.view = AudioView::Waveform,
                        ("View", Expr::Str(v)) if &**v == "Spectrogram" => g.view = AudioView::Spectrogram,
                        _ => return unknown_option(name),
                    }
                }
                Graphic::Audio(g)
            }
            _ => return wrong(format!("`{}` is no picture", names::of_head(head))),
        })
    }

    /// The expression that writes this picture.
    pub fn to_expr(&self) -> Expr {
        let option = |name, value| Expr::rule(Expr::sym(name), value);
        match self {
            Graphic::D2(g) => {
                let mut args = vec![from_nodes(&g.nodes)];
                g.frame.options(&mut args);
                Expr::call("Graphics", args)
            }
            Graphic::D3(g) => {
                let mut args = vec![from_nodes(&g.nodes)];
                g.frame.options(&mut args);
                Expr::call("Graphics3D", args)
            }
            Graphic::Grid(g) => {
                let cells: Vec<Expr> = g.cells.iter().map(from_cell).collect();
                let (head, content) = if g.rows() <= 1 {
                    ("GraphicsRow", Expr::list(cells))
                } else if g.columns == 1 {
                    ("GraphicsColumn", Expr::list(cells))
                } else {
                    ("GraphicsGrid", Expr::list(cells.chunks(g.columns).map(|r| Expr::list(r.to_vec())).collect::<Vec<_>>()))
                };
                let mut args = vec![content];
                args.extend(g.title.clone().map(|t| option("PlotLabel", t)));
                args.extend(g.framed.then(|| option("Frame", Expr::Bool(true))));
                Expr::call(head, args)
            }
            Graphic::Geo(g) => {
                let mut args = vec![from_nodes(&g.nodes)];
                args.extend(g.range.map(|r| option("GeoRange", Expr::list(r.map(|p| from_geo_point(&p))))));
                args.extend(g.title.clone().map(|t| option("PlotLabel", t)));
                Expr::call("GeoGraphics", args)
            }
            Graphic::Score(g) => {
                let note = |n: &Note| {
                    let pitch = match n.pitches[..] {
                        [] => Expr::sym("None"),
                        [p] => Expr::int(i64::from(p)),
                        _ => Expr::list(n.pitches.iter().map(|p| Expr::int(i64::from(*p))).collect::<Vec<_>>()),
                    };
                    Expr::call("SoundNote", [pitch, Expr::vector(vec![n.start, n.start + n.beats]), Expr::Real(n.loudness), Expr::int(i64::from(n.voice))])
                };
                Expr::call("Sound", [Expr::list(g.notes.iter().map(note).collect::<Vec<_>>()), option("Tempo", Expr::Real(g.tempo))])
            }
            Graphic::Audio(g) => {
                let samples = g.channels.first().map_or(0, |c| c.len());
                let content = if samples == 0 { Expr::list([]) } else { Expr::matrix(samples, g.channels.concat()) };
                let view = if g.view == AudioView::Waveform { "Waveform" } else { "Spectrogram" };
                Expr::call("Audio", [content, option("SampleRate", Expr::Real(g.rate)), option("View", Expr::string(view))])
            }
        }
    }
}
