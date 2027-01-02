//! Pictures as data: what a renderer draws and rules rewrite, with no trace of how it is drawn.
//!
//! A [`Graphic`] is a scene in the coordinates of the mathematics, all in `f64`. It converts to the expression that writes
//! it and back ([`Graphic::to_expr`], [`Graphic::from_expr`]), so what rewrites terms works on any picture.
//! A list scopes its style directives: each applies to what follows it in the list. [`Graphic2D::walk`] and
//! [`Graphic3D::walk`] visit the primitives with their directives resolved into one [`Style`].
//!
//! `plots` samples functions into curves and holds what all plots share; `plots_2d`, `plots_fields`, `plots_3d`, `plots_data`
//! and `plots_media` build the other pictures. A new plot adds a generator to one of them and registers its name.

mod color;
mod expr;
pub mod plots;
mod plots_2d;
pub mod plots_3d;
mod plots_data;
pub mod plots_fields;
pub mod plots_media;

pub use color::{Color, ColorMap};

use crate::expr::{Expr, Registry};
use std::sync::Arc;

pub type Point2 = [f64; 2];
pub type Point3 = [f64; 3];

/// Any picture: the value of `graphics(...)` and of every plot.
#[derive(Clone, Debug, PartialEq)]
pub enum Graphic {
    D2(Graphic2D),
    D3(Graphic3D),
    Grid(GraphicGrid),
    Geo(GeoGraphic),
    Score(ScoreGraphic),
    Audio(AudioGraphic),
}

pub fn register(r: &mut Registry) {
    color::register(r);
    expr::register(r);
    plots::register(r);
    plots_2d::register(r);
    plots_fields::register(r);
    plots_3d::register(r);
    plots_data::register(r);
    plots_media::register(r);
}

/// A length on the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Size {
    /// A fraction of the picture's width.
    Scaled(f64),
    /// Points: 1/72 inch at the picture's normal size.
    Points(f64),
}

/// One change of style, in force until the end of its list.
#[derive(Clone, Debug, PartialEq)]
pub enum Directive {
    Color(Color),
    Opacity(f64),
    Thickness(Size),
    PointSize(Size),
    /// Lengths of dash, gap, dash, ... as fractions of the picture's width; empty for a whole line.
    Dashing(Vec<f64>),
    FontSize(f64),
    /// The outline of filled shapes; `None` for no outline.
    Edge(Option<Color>),
    /// The inside of filled shapes, where it differs from the colour; `None` for no filling.
    Face(Option<Color>),
}

/// The style in force at a primitive.
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    /// `None`: the renderer's foreground colour.
    pub color: Option<Color>,
    pub opacity: f64,
    pub thickness: Size,
    pub point_size: Size,
    pub dash: Vec<f64>,
    pub font_size: f64,
    pub edge: Option<Color>,
    /// Whether filled shapes are filled, and with what if not with `color`.
    pub filled: bool,
    pub face: Option<Color>,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            color: None,
            opacity: 1.0,
            thickness: Size::Points(1.0),
            point_size: Size::Points(4.0),
            dash: Vec::new(),
            font_size: 12.0,
            edge: None,
            filled: true,
            face: None,
        }
    }
}

impl Style {
    pub fn apply(&mut self, d: &Directive) {
        match d {
            Directive::Color(c) => {
                self.color = Some(*c);
                self.face = None;
            }
            Directive::Opacity(o) => self.opacity = *o,
            Directive::Thickness(t) => self.thickness = *t,
            Directive::PointSize(s) => self.point_size = *s,
            Directive::Dashing(d) => self.dash.clone_from(d),
            Directive::FontSize(s) => self.font_size = *s,
            Directive::Edge(c) => self.edge = *c,
            Directive::Face(c) => {
                self.filled = c.is_some();
                self.face = *c;
            }
        }
    }
}

/// Text or a formula at a point: any expression, typeset by `syntax::typeset`; a string is plain text.
#[derive(Clone, Debug, PartialEq)]
pub struct Label<P> {
    pub content: Expr,
    pub at: P,
    /// Which point of the text's box sits at `at`: (0, 0) its middle, (-1, -1) its lower left corner.
    pub anchor: Point2,
}

/// A point the reader drags.
#[derive(Clone, Debug, PartialEq)]
pub struct Locator {
    /// What the point is called where it is defined, so a drag knows what to change.
    pub name: Option<Arc<str>>,
    pub at: Point2,
}

/// A circle, an ellipse or an arc of one; a disk or a sector.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Round {
    pub center: Point2,
    pub radii: Point2,
    /// From and to, in radians counterclockwise from the x axis.
    pub arc: Option<[f64; 2]>,
}

/// An unbroken piece of a curve.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Seg {
    pub points: Vec<Point2>,
}

/// Where a curve is not simply continuous.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gap {
    /// Both sides meet at a point the function leaves out: a hollow marker.
    Hole { at: Point2 },
    /// The function's own value beside a hole or a jump: a filled marker.
    Filled { at: Point2 },
    /// The sides end at different heights.
    Jump { x: f64, left: f64, right: f64 },
    /// A side grows without bound.
    Pole { x: f64 },
}

/// A sampled curve: its pieces from left to right, and what lies between them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CurveRun {
    pub segs: Vec<Seg>,
    pub gaps: Vec<Gap>,
}

/// Numbers over a rectangle, in rows from the bottom up, for fields and arrays.
#[derive(Clone, Debug, PartialEq)]
pub struct Raster {
    pub columns: usize,
    pub values: Arc<[f64]>,
    pub min: Point2,
    pub max: Point2,
    /// The values at the ends of the colour map.
    pub range: [f64; 2],
    pub colors: ColorMap,
}

/// Colours over a rectangle, in rows from the bottom up.
#[derive(Clone, Debug, PartialEq)]
pub struct RgbaRaster {
    pub columns: usize,
    /// Red, green, blue and opacity of each cell, sRGB encoded.
    pub pixels: Arc<[u8]>,
    pub min: Point2,
    pub max: Point2,
}

/// A part of a flat picture.
#[derive(Clone, Debug, PartialEq)]
pub enum Node2 {
    Group(Vec<Node2>),
    Style(Directive),
    Points(Vec<Point2>),
    Line(Vec<Point2>),
    Polygon(Vec<Point2>),
    /// Cubic pieces that share their end points: 4 points, then 3 more for each piece.
    Bezier(Vec<Point2>),
    /// A line with a head at its last point.
    Arrow(Vec<Point2>),
    Circle(Round),
    Disk(Round),
    Rectangle { min: Point2, max: Point2 },
    Text(Label<Point2>),
    Locator(Locator),
    Curve(CurveRun),
    Raster(Raster),
    RgbaRaster(RgbaRaster),
    /// A picture within the picture. No size: its natural one.
    Inset { graphic: Arc<Graphic>, at: Point2, size: Option<Point2> },
}

/// How an axis maps numbers to lengths.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AxisScale {
    #[default]
    Linear,
    Log,
}

impl AxisScale {
    /// Where `x` lies: equal steps of the result are equal lengths. Not finite off a logarithmic axis.
    pub fn place(self, x: f64) -> f64 {
        match self {
            AxisScale::Linear => x,
            AxisScale::Log => x.log10(),
        }
    }

    /// The number at a place.
    pub fn value(self, place: f64) -> f64 {
        match self {
            AxisScale::Linear => place,
            AxisScale::Log => 10f64.powf(place),
        }
    }

    /// About `count` round numbers from `lo` to `hi`.
    pub fn ticks(self, lo: f64, hi: f64, count: usize) -> Vec<f64> {
        if !(self.place(lo) < self.place(hi)) || !self.place(lo).is_finite() || !self.place(hi).is_finite() {
            return Vec::new();
        }
        if self == AxisScale::Log && self.place(hi) - self.place(lo) >= 1.5 {
            let (from, to) = (lo.log10().ceil() as i32, hi.log10().floor() as i32);
            let step = ((to - from + 1) as usize).div_ceil(count.max(1)).max(1);
            return (from..=to).step_by(step).map(|e| 10f64.powi(e)).collect();
        }
        let rough = (hi - lo) / count.max(1) as f64;
        let power = 10f64.powf(rough.log10().floor());
        let step = [1.0, 2.0, 5.0, 10.0].into_iter().map(|m| m * power).find(|s| *s >= rough).unwrap_or(rough);
        if !(step > 0.0) || !step.is_finite() {
            return Vec::new();
        }
        let (from, to) = ((lo / step).ceil(), (hi / step + 1e-9).floor());
        // A step below the last digit of the ends would not move.
        if from.abs().max(to.abs()) > 1e15 {
            return Vec::new();
        }
        // Dividing by the inverse of a small step keeps 0.3 from becoming 0.30000000000000004.
        let inverse = (1.0 / step).round();
        (from as i64..=to as i64).map(|k| if step < 1.0 { k as f64 / inverse } else { k as f64 * step }).collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Axis {
    /// `None`: as far as the content reaches.
    pub range: Option<[f64; 2]>,
    pub scale: AxisScale,
    pub label: Option<Expr>,
    /// The places to mark and what to write there, instead of round numbers.
    pub ticks: Option<Vec<(f64, Expr)>>,
}

/// Height over width.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Aspect {
    /// One unit is as long on both axes.
    #[default]
    Equal,
    Ratio(f64),
}

/// What surrounds a flat picture.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame2 {
    pub x: Axis,
    pub y: Axis,
    pub aspect: Aspect,
    pub axes: bool,
    pub frame: bool,
    pub grid: bool,
    pub title: Option<Expr>,
    pub background: Option<Color>,
    /// The names of the curves, in order.
    pub legend: Vec<Expr>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Graphic2D {
    pub nodes: Vec<Node2>,
    pub frame: Frame2,
}

/// A triangle mesh.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mesh3D {
    pub positions: Vec<Point3>,
    /// One per position, or empty for flat faces.
    pub normals: Vec<Point3>,
    /// One per position, or empty for the style's colour.
    pub colors: Vec<Color>,
    /// Three positions per triangle, counterclockwise seen from outside.
    pub triangles: Vec<[u32; 3]>,
    /// Lines to draw on the surface, through positions.
    pub lines: Vec<Vec<u32>>,
}

/// A part of a picture in space.
#[derive(Clone, Debug, PartialEq)]
pub enum Node3 {
    Group(Vec<Node3>),
    Style(Directive),
    Points(Vec<Point3>),
    Line(Vec<Point3>),
    Arrow(Vec<Point3>),
    Polygon(Vec<Point3>),
    Sphere { center: Point3, radius: f64 },
    Cuboid { min: Point3, max: Point3 },
    Cylinder { from: Point3, to: Point3, radius: f64 },
    Cone { from: Point3, to: Point3, radius: f64 },
    Tube { path: Vec<Point3>, radius: f64 },
    Text(Label<Point3>),
    Mesh(Arc<Mesh3D>),
}

/// What surrounds a picture in space, and where it is seen from.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame3 {
    pub axes: [Axis; 3],
    /// The box's edges compared to each other; `None`: as the content.
    pub box_ratios: Option<Point3>,
    /// The eye, in units of the box's longest edge, from the box's middle.
    pub view_point: Point3,
    pub view_up: Point3,
    pub boxed: bool,
    pub show_axes: bool,
    pub title: Option<Expr>,
    pub background: Option<Color>,
}

impl Default for Frame3 {
    fn default() -> Self {
        Frame3 {
            axes: Default::default(),
            box_ratios: None,
            view_point: [1.3, -2.4, 2.0],
            view_up: [0.0, 0.0, 1.0],
            boxed: true,
            show_axes: false,
            title: None,
            background: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Graphic3D {
    pub nodes: Vec<Node3>,
    pub frame: Frame3,
}

/// A cell of a grid.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Graphic(Arc<Graphic>),
    /// Any other value, typeset.
    Value(Expr),
    Empty,
}

/// Pictures in rows and columns.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphicGrid {
    /// At least 1. The cells follow row by row, and fill the last row.
    pub columns: usize,
    pub cells: Vec<Cell>,
    pub title: Option<Expr>,
    /// Lines around the cells.
    pub framed: bool,
}

/// A place on the Earth in degrees, north and east positive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeoPoint {
    pub latitude: f64,
    pub longitude: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GeoNode {
    Group(Vec<GeoNode>),
    Style(Directive),
    Marker { at: GeoPoint, label: Option<Expr> },
    /// The shortest way over the globe from each point to the next.
    Path(Vec<GeoPoint>),
    Polygon(Vec<GeoPoint>),
    /// All places within `radius` metres.
    Disk { center: GeoPoint, radius: f64 },
}

/// A map.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GeoGraphic {
    pub nodes: Vec<GeoNode>,
    /// South west and north east corners; `None`: as far as the content reaches.
    pub range: Option<[GeoPoint; 2]>,
    pub title: Option<Expr>,
}

/// A note, a chord or a rest. Times are in beats.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    /// Semitones from middle C, one per note of a chord; empty for a rest.
    pub pitches: Vec<i32>,
    pub start: f64,
    pub beats: f64,
    /// 0 to 1.
    pub loudness: f64,
    pub voice: u16,
}

/// Music on staves.
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreGraphic {
    pub notes: Vec<Note>,
    /// Beats per minute.
    pub tempo: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioView {
    Waveform,
    Spectrogram,
}

/// Sampled sound.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioGraphic {
    /// Samples per second.
    pub rate: f64,
    pub channels: Vec<Arc<[f64]>>,
    pub view: AudioView,
}

/// The box of what was added, over finite coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds<const N: usize> {
    pub min: [f64; N],
    pub max: [f64; N],
}

impl<const N: usize> Bounds<N> {
    pub const EMPTY: Self = Bounds { min: [f64::INFINITY; N], max: [f64::NEG_INFINITY; N] };

    pub fn add(&mut self, p: [f64; N]) {
        for i in 0..N {
            if p[i].is_finite() {
                self.min[i] = self.min[i].min(p[i]);
                self.max[i] = self.max[i].max(p[i]);
            }
        }
    }

    /// The box from `p - r` to `p + r`.
    fn around(&mut self, p: [f64; N], r: [f64; N]) {
        self.add(std::array::from_fn(|i| p[i] - r[i].abs()));
        self.add(std::array::from_fn(|i| p[i] + r[i].abs()));
    }

    /// The extent along axis `i`, if anything has one.
    pub fn range(&self, i: usize) -> Option<[f64; 2]> {
        (self.min[i] <= self.max[i]).then_some([self.min[i], self.max[i]])
    }
}

/// Room around content: a twenty-fifth on both sides, and something for a single number.
fn padded([lo, hi]: [f64; 2], scale: AxisScale) -> [f64; 2] {
    let (a, b) = (scale.place(lo), scale.place(hi));
    if !a.is_finite() || !b.is_finite() {
        return [lo, hi];
    }
    let pad = if b > a { 0.04 * (b - a) } else if scale == AxisScale::Linear && a != 0.0 { 0.5 * a.abs() } else { 1.0 };
    [scale.value(a - pad), scale.value(b + pad)]
}

impl Graphic2D {
    /// Visits the primitives in drawing order, each with its style. Groups and directives are not visited themselves.
    pub fn walk(&self, visit: &mut dyn FnMut(&Node2, &Style)) {
        fn group(nodes: &[Node2], mut style: Style, visit: &mut dyn FnMut(&Node2, &Style)) {
            for node in nodes {
                match node {
                    Node2::Group(inner) => group(inner, style.clone(), visit),
                    Node2::Style(d) => style.apply(d),
                    _ => visit(node, &style),
                }
            }
        }
        group(&self.nodes, Style::default(), visit);
    }

    /// The box around the content.
    pub fn bounds(&self) -> Bounds<2> {
        let mut b = Bounds::EMPTY;
        self.walk(&mut |node, _| match node {
            Node2::Points(p) | Node2::Line(p) | Node2::Polygon(p) | Node2::Bezier(p) | Node2::Arrow(p) => p.iter().for_each(|p| b.add(*p)),
            Node2::Circle(c) | Node2::Disk(c) => match c.arc {
                None => b.around(c.center, c.radii),
                Some([from, to]) => {
                    let at = |t: f64| [c.center[0] + c.radii[0] * t.cos(), c.center[1] + c.radii[1] * t.sin()];
                    b.add(at(from));
                    b.add(at(to));
                    if matches!(node, Node2::Disk(_)) {
                        b.add(c.center);
                    }
                    // The arc's extremes lie on the axes.
                    let (lo, hi) = (from.min(to), from.max(to));
                    let quarter = std::f64::consts::FRAC_PI_2;
                    let first = (lo / quarter).ceil();
                    (0..4).map(|k| (first + k as f64) * quarter).filter(|t| *t <= hi).for_each(|t| b.add(at(t)));
                }
            },
            Node2::Rectangle { min, max } => [min, max].into_iter().for_each(|p| b.add(*p)),
            Node2::Raster(Raster { min, max, .. }) | Node2::RgbaRaster(RgbaRaster { min, max, .. }) => [min, max].into_iter().for_each(|p| b.add(*p)),
            Node2::Text(l) => b.add(l.at),
            Node2::Locator(l) => b.add(l.at),
            Node2::Inset { at, size, .. } => b.around(*at, size.map_or([0.0; 2], |s| [s[0] / 2.0, s[1] / 2.0])),
            Node2::Curve(run) => {
                run.segs.iter().flat_map(|s| &s.points).for_each(|p| b.add(*p));
                for gap in &run.gaps {
                    if let Gap::Hole { at } | Gap::Filled { at } = gap {
                        b.add(*at);
                    }
                }
            }
            Node2::Group(_) | Node2::Style(_) => {}
        });
        b
    }

    /// What the axes show: the ranges asked for, else the content with some room around it.
    pub fn view(&self) -> [[f64; 2]; 2] {
        let mut bounds = None;
        [&self.frame.x, &self.frame.y].map(|axis| axis.range).iter().enumerate().map(|(i, range)| {
            range.unwrap_or_else(|| {
                let scale = if i == 0 { self.frame.x.scale } else { self.frame.y.scale };
                bounds.get_or_insert_with(|| self.bounds()).range(i).map_or([0.0, 1.0], |r| padded(r, scale))
            })
        }).collect::<Vec<_>>().try_into().unwrap_or([[0.0, 1.0]; 2])
    }

    /// The points the reader can drag.
    pub fn locators(&self) -> Vec<Locator> {
        let mut out = Vec::new();
        self.walk(&mut |node, _| if let Node2::Locator(l) = node { out.push(l.clone()) });
        out
    }

    /// The sampled curves.
    pub fn curves(&self) -> Vec<CurveRun> {
        let mut out = Vec::new();
        self.walk(&mut |node, _| if let Node2::Curve(c) = node { out.push(c.clone()) });
        out
    }
}

impl Graphic3D {
    /// Visits the primitives in order, each with its style.
    pub fn walk(&self, visit: &mut dyn FnMut(&Node3, &Style)) {
        fn group(nodes: &[Node3], mut style: Style, visit: &mut dyn FnMut(&Node3, &Style)) {
            for node in nodes {
                match node {
                    Node3::Group(inner) => group(inner, style.clone(), visit),
                    Node3::Style(d) => style.apply(d),
                    _ => visit(node, &style),
                }
            }
        }
        group(&self.nodes, Style::default(), visit);
    }

    /// The box around the content.
    pub fn bounds(&self) -> Bounds<3> {
        let mut b = Bounds::EMPTY;
        self.walk(&mut |node, _| match node {
            Node3::Points(p) | Node3::Line(p) | Node3::Arrow(p) | Node3::Polygon(p) => p.iter().for_each(|p| b.add(*p)),
            Node3::Sphere { center, radius } => b.around(*center, [*radius; 3]),
            Node3::Cuboid { min, max } => [min, max].into_iter().for_each(|p| b.add(*p)),
            Node3::Cylinder { from, to, radius } => [from, to].into_iter().for_each(|p| b.around(*p, [*radius; 3])),
            Node3::Cone { from, to, radius } => {
                b.around(*from, [*radius; 3]);
                b.add(*to);
            }
            Node3::Tube { path, radius } => path.iter().for_each(|p| b.around(*p, [*radius; 3])),
            Node3::Text(l) => b.add(l.at),
            Node3::Mesh(m) => m.positions.iter().for_each(|p| b.add(*p)),
            Node3::Group(_) | Node3::Style(_) => {}
        });
        b
    }
}

impl GraphicGrid {
    pub fn rows(&self) -> usize {
        self.cells.len().div_ceil(self.columns.max(1))
    }
}

impl From<Graphic> for Expr {
    fn from(g: Graphic) -> Expr {
        Expr::Graphic(Arc::new(g))
    }
}
