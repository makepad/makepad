use {
    super::{
        geom::{Point, Size, Transform},
        glyph_outline::{Command, GlyphOutline},
        image::{Bgra, SubimageMut},
    },
    std::fmt,
};

const CHANNEL_R: u8 = 0b001;
const CHANNEL_G: u8 = 0b010;
const CHANNEL_B: u8 = 0b100;

const COLOR_YELLOW: u8 = CHANNEL_R | CHANNEL_G;
const COLOR_MAGENTA: u8 = CHANNEL_R | CHANNEL_B;
const COLOR_CYAN: u8 = CHANNEL_G | CHANNEL_B;
const COLOR_WHITE: u8 = CHANNEL_R | CHANNEL_G | CHANNEL_B;

const EDGE_COLORS: [u8; 3] = [COLOR_CYAN, COLOR_MAGENTA, COLOR_YELLOW];

/// How far, in pixels, a flattened curve may lie from the curve itself: under a third of the
/// encoded distance's step at the default radius.
const FLATTEN_TOLERANCE: f32 = 0.01;
const MAX_QUADRATIC_STEPS: f32 = 64.0;
const MAX_CUBIC_STEPS: f32 = 96.0;

/// The nearest segment of each colour channel, then of the whole shape.
const SELECTORS: usize = 4;
const NEAREST: usize = 3;

pub struct Msdfer {
    settings: Settings,
}

impl Msdfer {
    pub fn new(settings: Settings) -> Self {
        Self { settings }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    pub fn outline_to_msdf(
        &mut self,
        outline: &GlyphOutline,
        dpxs_per_em: f32,
        output: &mut SubimageMut<'_, Bgra>,
    ) {
        let output_size = output.size();
        let inner_size = output_size
            .width
            .checked_sub(self.settings.padding * 2)
            .zip(output_size.height.checked_sub(self.settings.padding * 2))
            .map(|(width, height)| Size::new(width, height))
            .expect("output image must include msdf padding on all sides");

        let mut shape = Shape::from_outline(outline);
        color_shape_edges(&mut shape, self.settings.corner_angle_threshold);
        let transform = outline.rasterize_transform(dpxs_per_em);
        let edges = flatten_shape(&shape, transform, inner_size.height);
        let encode = |distance| encode_sdf_distance(distance, self.settings.radius, self.settings.cutoff).to_bits();

        // One pixel over, a distance changes by a pixel at most: what the neighbour found bounds
        // the search, so only the edges near a pixel are looked at.
        let mut row_reach = [f32::INFINITY; SELECTORS];
        for y in 0..output_size.height {
            let mut reach = row_reach;
            for x in 0..output_size.width {
                let point = Point::new(
                    x as f32 - self.settings.padding as f32 + 0.5,
                    y as f32 - self.settings.padding as f32 + 0.5,
                );
                let nearest = nearest_segments(&edges, point, reach);
                reach = nearest.map(|found| found.distance_sq.sqrt() + 1.001);
                if x == 0 {
                    row_reach = reach;
                }
                let Some(min_distance) = nearest[NEAREST].distance() else {
                    output[Point::new(x, y)] = Bgra::new(0, 0, 0, 255);
                    continue;
                };
                let channel = |index: usize| encode(nearest[index].pseudo_distance().unwrap_or(min_distance));
                output[Point::new(x, y)] = Bgra::new(channel(2), channel(1), channel(0), encode(min_distance));
            }
        }
    }
}

/// The nearest segment of each selector, looking no further than `reach` for it.
fn nearest_segments(edges: &[FlatEdge], point: Point<f32>, reach: [f32; SELECTORS]) -> [Nearest; SELECTORS] {
    let mut nearest = [Nearest::NONE; SELECTORS];
    let mut limit = reach.map(|reach| reach * reach);
    for edge in edges {
        // (the whole shape's limit is never above a channel's)
        let mut edge_limit = 0.0f32;
        for (channel, limit) in limit[..NEAREST].iter().enumerate() {
            if edge.color & (1 << channel) != 0 {
                edge_limit = edge_limit.max(*limit);
            }
        }
        if edge.bounds.distance_sq(point) > edge_limit {
            continue;
        }
        let selected = edge.color | 1 << NEAREST;
        for segment in &edge.segments {
            let candidate = segment.nearest(point);
            for index in 0..SELECTORS {
                if selected & (1 << index) != 0 && candidate.is_better(&nearest[index]) {
                    nearest[index] = candidate;
                    limit[index] = limit[index].min(candidate.distance_sq);
                }
            }
        }
    }
    nearest
}

impl fmt::Debug for Msdfer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Msdfer").finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub padding: usize,
    pub radius: f32,
    pub cutoff: f32,
    pub corner_angle_threshold: f32,
}

#[derive(Clone, Debug)]
struct Shape {
    contours: Vec<Contour>,
}

impl Shape {
    fn from_outline(outline: &GlyphOutline) -> Self {
        let mut contours = Vec::new();
        let mut edges = Vec::new();
        let mut first = None;
        let mut last = None;

        for command in outline.commands().iter().copied() {
            match command {
                Command::MoveTo(p) => {
                    push_contour_if_non_empty(&mut contours, &mut edges, first, last);
                    first = Some(p);
                    last = Some(p);
                }
                Command::LineTo(p1) => {
                    if let Some(p0) = last {
                        edges.push(Edge::linear(p0, p1));
                        last = Some(p1);
                    }
                }
                Command::QuadTo(p1, p2) => {
                    if let Some(p0) = last {
                        edges.push(Edge::quadratic(p0, p1, p2));
                        last = Some(p2);
                    }
                }
                Command::CurveTo(p1, p2, p3) => {
                    if let Some(p0) = last {
                        edges.push(Edge::cubic(p0, p1, p2, p3));
                        last = Some(p3);
                    }
                }
                Command::Close => {
                    push_contour_if_non_empty(&mut contours, &mut edges, first, last);
                    first = None;
                    last = None;
                }
            }
        }

        push_contour_if_non_empty(&mut contours, &mut edges, first, last);
        Self { contours }
    }
}

fn push_contour_if_non_empty(
    contours: &mut Vec<Contour>,
    edges: &mut Vec<Edge>,
    first: Option<Point<f32>>,
    last: Option<Point<f32>>,
) {
    if edges.is_empty() {
        return;
    }
    if let (Some(first), Some(last)) = (first, last) {
        if !is_point_almost_equal(first, last) {
            edges.push(Edge::linear(last, first));
        }
    }
    contours.push(Contour {
        edges: std::mem::take(edges),
    });
}

fn color_shape_edges(shape: &mut Shape, corner_angle_threshold: f32) {
    for contour in &mut shape.contours {
        color_contour_edges(contour, corner_angle_threshold);
    }
}

fn color_contour_edges(contour: &mut Contour, corner_angle_threshold: f32) {
    let edge_count = contour.edges.len();
    if edge_count == 0 {
        return;
    }

    let corners = detect_corners(contour, corner_angle_threshold);
    if !corners.iter().any(|is_corner| *is_corner) {
        for edge in &mut contour.edges {
            edge.color = COLOR_WHITE;
        }
        return;
    }

    for start_color in 0..EDGE_COLORS.len() {
        let colors = colors_from_corners(edge_count, &corners, start_color);
        if is_valid_coloring(&colors, &corners) {
            for (edge, color) in contour.edges.iter_mut().zip(colors.iter().copied()) {
                edge.color = color;
            }
            return;
        }
    }

    let mut colors = (0..edge_count)
        .map(|index| EDGE_COLORS[index % EDGE_COLORS.len()])
        .collect::<Vec<_>>();
    if edge_count > 1 && colors[edge_count - 1] == colors[0] {
        colors[edge_count - 1] = EDGE_COLORS[(edge_count + 1) % EDGE_COLORS.len()];
    }
    for (edge, color) in contour.edges.iter_mut().zip(colors.iter().copied()) {
        edge.color = color;
    }
}

fn detect_corners(contour: &Contour, corner_angle_threshold: f32) -> Vec<bool> {
    let edge_count = contour.edges.len();
    if edge_count == 0 {
        return Vec::new();
    }

    let cross_threshold = corner_angle_threshold
        .clamp(0.0, std::f32::consts::PI)
        .sin();
    let mut corners = vec![false; edge_count];
    for (edge_index, is_corner_flag) in corners.iter_mut().enumerate().take(edge_count) {
        let prev_direction = contour.edges[edge_index].tangent_end().normalized();
        let next_direction = contour.edges[(edge_index + 1) % edge_count]
            .tangent_start()
            .normalized();
        if prev_direction.is_zero() || next_direction.is_zero() {
            *is_corner_flag = true;
            continue;
        }
        *is_corner_flag = is_corner(prev_direction, next_direction, cross_threshold);
    }
    corners
}

fn is_corner(prev_direction: Vec2, next_direction: Vec2, cross_threshold: f32) -> bool {
    prev_direction.cross(next_direction).abs() > cross_threshold
        || prev_direction.dot(next_direction) <= 0.0
}

fn colors_from_corners(edge_count: usize, corners: &[bool], start_color: usize) -> Vec<u8> {
    let mut colors = Vec::with_capacity(edge_count);
    let mut color_index = start_color;
    for is_corner in corners.iter().copied().take(edge_count) {
        colors.push(EDGE_COLORS[color_index]);
        if is_corner {
            color_index = (color_index + 1) % EDGE_COLORS.len();
        }
    }
    colors
}

fn is_valid_coloring(colors: &[u8], corners: &[bool]) -> bool {
    if colors.len() != corners.len() {
        return false;
    }
    for edge_index in 0..colors.len() {
        if corners[edge_index] && colors[edge_index] == colors[(edge_index + 1) % colors.len()] {
            return false;
        }
    }
    true
}

fn flatten_shape(shape: &Shape, transform: Transform<f32>, inner_height: usize) -> Vec<FlatEdge> {
    shape
        .contours
        .iter()
        .flat_map(|contour| &contour.edges)
        .filter_map(|edge| flatten_edge(*edge, transform, inner_height))
        .collect()
}

/// The steps that keep a curve within `FLATTEN_TOLERANCE`: the error of `n` equal steps is an
/// eighth of the second derivative over `n` squared.
fn curve_steps(second_derivative: f32, max: f32) -> usize {
    (second_derivative / (8.0 * FLATTEN_TOLERANCE)).sqrt().ceil().clamp(1.0, max) as usize
}

fn second_difference(p0: Point<f32>, p1: Point<f32>, p2: Point<f32>) -> f32 {
    Vec2 { x: p0.x - 2.0 * p1.x + p2.x, y: p0.y - 2.0 * p1.y + p2.y }.length()
}

/// None for an edge without length.
fn flatten_edge(edge: Edge, transform: Transform<f32>, inner_height: usize) -> Option<FlatEdge> {
    let map = |p| transform_point_to_image(p, transform, inner_height);
    let mut segments = Vec::new();
    match edge.segment {
        EdgeSegment::Linear { p0, p1 } => push_flat_segment(map(p0), map(p1), &mut segments),
        EdgeSegment::Quadratic { p0, p1, p2 } => {
            let (p0, p1, p2) = (map(p0), map(p1), map(p2));
            let steps = curve_steps(2.0 * second_difference(p0, p1, p2), MAX_QUADRATIC_STEPS);
            flatten_curve(p0, p2, steps, |t| quadratic_point(p0, p1, p2, t), &mut segments);
        }
        EdgeSegment::Cubic { p0, p1, p2, p3 } => {
            let (p0, p1, p2, p3) = (map(p0), map(p1), map(p2), map(p3));
            let bend = second_difference(p0, p1, p2).max(second_difference(p1, p2, p3));
            let steps = curve_steps(6.0 * bend, MAX_CUBIC_STEPS);
            flatten_curve(p0, p3, steps, |t| cubic_point(p0, p1, p2, p3, t), &mut segments);
        }
    }
    segments.first_mut()?.starts_edge = true;
    segments.last_mut()?.ends_edge = true;
    let bounds = segments.iter().fold(Bounds::EMPTY, |bounds, segment| bounds.with(segment.p0).with(segment.p1));
    Some(FlatEdge { color: edge.color, bounds, segments })
}

/// The curve's own end points, not computed ones: a corner's two edges meet in the same point.
fn flatten_curve(start: Point<f32>, end: Point<f32>, steps: usize, at: impl Fn(f32) -> Point<f32>, segments: &mut Vec<FlatSegment>) {
    let mut prev = start;
    for step in 1..=steps {
        let next = if step == steps { end } else { at(step as f32 / steps as f32) };
        push_flat_segment(prev, next, segments);
        prev = next;
    }
}

fn push_flat_segment(p0: Point<f32>, p1: Point<f32>, segments: &mut Vec<FlatSegment>) {
    if is_point_almost_equal(p0, p1) {
        return;
    }
    let along = Vec2::from_points(p0, p1);
    let length = along.length();
    let direction = Vec2 { x: along.x / length, y: along.y / length };
    segments.push(FlatSegment { p0, p1, direction, length, starts_edge: false, ends_edge: false });
}

fn transform_point_to_image(
    point: Point<f32>,
    transform: Transform<f32>,
    inner_height: usize,
) -> Point<f32> {
    let p = point.apply_transform(transform);
    Point::new(p.x, inner_height as f32 - 1.0 - p.y)
}

fn encode_sdf_distance(distance: f32, radius: f32, cutoff: f32) -> sdfer::Unorm8 {
    let safe_radius = radius.max(0.0001);
    sdfer::Unorm8::encode(1.0 - (distance / safe_radius + cutoff))
}

fn quadratic_point(p0: Point<f32>, p1: Point<f32>, p2: Point<f32>, t: f32) -> Point<f32> {
    let omt = 1.0 - t;
    Point::new(
        omt * omt * p0.x + 2.0 * omt * t * p1.x + t * t * p2.x,
        omt * omt * p0.y + 2.0 * omt * t * p1.y + t * t * p2.y,
    )
}

fn cubic_point(
    p0: Point<f32>,
    p1: Point<f32>,
    p2: Point<f32>,
    p3: Point<f32>,
    t: f32,
) -> Point<f32> {
    let omt = 1.0 - t;
    let omt2 = omt * omt;
    let t2 = t * t;
    Point::new(
        omt2 * omt * p0.x + 3.0 * omt2 * t * p1.x + 3.0 * omt * t2 * p2.x + t2 * t * p3.x,
        omt2 * omt * p0.y + 3.0 * omt2 * t * p1.y + 3.0 * omt * t2 * p2.y + t2 * t * p3.y,
    )
}

fn is_point_almost_equal(a: Point<f32>, b: Point<f32>) -> bool {
    const EPS: f32 = 0.0001;
    (a.x - b.x).abs() <= EPS && (a.y - b.y).abs() <= EPS
}

#[derive(Clone, Debug)]
struct Contour {
    edges: Vec<Edge>,
}

#[derive(Clone, Copy, Debug)]
struct Edge {
    segment: EdgeSegment,
    color: u8,
}

impl Edge {
    fn linear(p0: Point<f32>, p1: Point<f32>) -> Self {
        Self {
            segment: EdgeSegment::Linear { p0, p1 },
            color: COLOR_WHITE,
        }
    }

    fn quadratic(p0: Point<f32>, p1: Point<f32>, p2: Point<f32>) -> Self {
        Self {
            segment: EdgeSegment::Quadratic { p0, p1, p2 },
            color: COLOR_WHITE,
        }
    }

    fn cubic(p0: Point<f32>, p1: Point<f32>, p2: Point<f32>, p3: Point<f32>) -> Self {
        Self {
            segment: EdgeSegment::Cubic { p0, p1, p2, p3 },
            color: COLOR_WHITE,
        }
    }

    fn tangent_start(self) -> Vec2 {
        match self.segment {
            EdgeSegment::Linear { p0, p1 } => Vec2::from_points(p0, p1),
            EdgeSegment::Quadratic { p0, p1, p2 } => {
                let first = Vec2::from_points(p0, p1);
                if !first.is_zero() {
                    first
                } else {
                    Vec2::from_points(p0, p2)
                }
            }
            EdgeSegment::Cubic { p0, p1, p2, p3 } => {
                let first = Vec2::from_points(p0, p1);
                if !first.is_zero() {
                    first
                } else {
                    let second = Vec2::from_points(p0, p2);
                    if !second.is_zero() {
                        second
                    } else {
                        Vec2::from_points(p0, p3)
                    }
                }
            }
        }
    }

    fn tangent_end(self) -> Vec2 {
        match self.segment {
            EdgeSegment::Linear { p0, p1 } => Vec2::from_points(p0, p1),
            EdgeSegment::Quadratic { p0, p1, p2 } => {
                let first = Vec2::from_points(p1, p2);
                if !first.is_zero() {
                    first
                } else {
                    Vec2::from_points(p0, p2)
                }
            }
            EdgeSegment::Cubic { p0, p1, p2, p3 } => {
                let first = Vec2::from_points(p2, p3);
                if !first.is_zero() {
                    first
                } else {
                    let second = Vec2::from_points(p1, p3);
                    if !second.is_zero() {
                        second
                    } else {
                        Vec2::from_points(p0, p3)
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum EdgeSegment {
    Linear {
        p0: Point<f32>,
        p1: Point<f32>,
    },
    Quadratic {
        p0: Point<f32>,
        p1: Point<f32>,
        p2: Point<f32>,
    },
    Cubic {
        p0: Point<f32>,
        p1: Point<f32>,
        p2: Point<f32>,
        p3: Point<f32>,
    },
}

/// An axis-aligned box in image pixels.
#[derive(Clone, Copy, Debug)]
struct Bounds {
    min: Point<f32>,
    max: Point<f32>,
}

impl Bounds {
    const EMPTY: Self = Self {
        min: Point::new(f32::INFINITY, f32::INFINITY),
        max: Point::new(f32::NEG_INFINITY, f32::NEG_INFINITY),
    };

    fn with(self, p: Point<f32>) -> Self {
        Self {
            min: Point::new(self.min.x.min(p.x), self.min.y.min(p.y)),
            max: Point::new(self.max.x.max(p.x), self.max.y.max(p.y)),
        }
    }

    /// No point inside is nearer than this; zero within the box.
    fn distance_sq(&self, p: Point<f32>) -> f32 {
        let x = (self.min.x - p.x).max(p.x - self.max.x).max(0.0);
        let y = (self.min.y - p.y).max(p.y - self.max.y).max(0.0);
        x * x + y * y
    }
}

#[derive(Clone, Debug)]
struct FlatEdge {
    color: u8,
    bounds: Bounds,
    segments: Vec<FlatSegment>,
}

/// One line of a flattened edge, with what every pixel needs of it.
#[derive(Clone, Copy, Debug)]
struct FlatSegment {
    p0: Point<f32>,
    p1: Point<f32>,
    /// From `p0` to `p1`, of length one.
    direction: Vec2,
    length: f32,
    /// Its `p0` is the edge's start, its `p1` the edge's end: past those the edge's line goes on
    /// in the colour channels. A joint within a curve is no such end.
    starts_edge: bool,
    ends_edge: bool,
}

impl FlatSegment {
    fn nearest(&self, point: Point<f32>) -> Nearest {
        let from_start = Vec2::from_points(self.p0, point);
        let from_end = Vec2::from_points(self.p1, point);
        let (start_sq, end_sq) = (from_start.dot(from_start), from_end.dot(from_end));
        let along = from_start.dot(self.direction);
        let side = from_start.cross(self.direction);
        // Past an end the distance is to the end point itself, so the two segments that share it
        // find exactly the same distance and `overshoot` decides between them. Beside the segment
        // rounding must not take the distance above an end's: at a sharp corner the segment on the
        // other side would win, and its line has the point on the wrong side.
        let (distance_sq, overshoot, on_line) = if along <= 0.0 {
            (start_sq, -along, self.starts_edge)
        } else if along >= self.length {
            (end_sq, from_end.dot(self.direction).abs(), self.ends_edge)
        } else {
            ((side * side).min(start_sq).min(end_sq), 0.0, true)
        };
        Nearest { distance_sq, overshoot, side, on_line }
    }
}

/// A point's nearest place on a segment.
#[derive(Clone, Copy, Debug)]
struct Nearest {
    distance_sq: f32,
    /// How far along its line the point lies past the segment's end; zero beside the segment.
    overshoot: f32,
    /// The signed distance to the segment's line.
    side: f32,
    /// A colour channel measures to the segment's line here, not to its end point.
    on_line: bool,
}

impl Nearest {
    const NONE: Self = Self { distance_sq: f32::INFINITY, overshoot: 0.0, side: 0.0, on_line: false };

    /// Nearer, or as near and more beside its segment.
    fn is_better(&self, current: &Self) -> bool {
        self.distance_sq < current.distance_sq
            || (self.distance_sq == current.distance_sq && self.overshoot < current.overshoot)
    }

    /// The signed distance; None when there is no segment.
    fn distance(&self) -> Option<f32> {
        self.distance_sq.is_finite().then(|| {
            let distance = self.distance_sq.sqrt();
            if self.side < 0.0 { -distance } else { distance }
        })
    }

    /// The distance a colour channel stores: past an edge's end, to the line that goes on there.
    fn pseudo_distance(&self) -> Option<f32> {
        if self.on_line { Some(self.side) } else { self.distance() }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Vec2 {
    x: f32,
    y: f32,
}

impl Vec2 {
    fn from_points(p0: Point<f32>, p1: Point<f32>) -> Self {
        Self {
            x: p1.x - p0.x,
            y: p1.y - p0.y,
        }
    }

    fn is_zero(self) -> bool {
        const EPS: f32 = 0.000_001;
        self.x.abs() <= EPS && self.y.abs() <= EPS
    }

    fn normalized(self) -> Self {
        let length_sq = self.x * self.x + self.y * self.y;
        if length_sq <= 0.000_000_1 {
            return Self::default();
        }
        let inv_length = length_sq.sqrt().recip();
        Self {
            x: self.x * inv_length,
            y: self.y * inv_length,
        }
    }

    fn dot(self, other: Self) -> f32 {
        self.x * other.x + self.y * other.y
    }

    fn cross(self, other: Self) -> f32 {
        self.x * other.y - self.y * other.x
    }

    fn length(self) -> f32 {
        self.dot(self).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{font::{Font, FontId}, font_face::FontFace, raster, HostBuf};

    /// Every pixel against the curves themselves, cut far finer than the renderer cuts them: the
    /// plain distance to a step, the colour channels on the right side of the edge. (`C` at 64 has
    /// a pixel straight beside a sharp corner.)
    #[test]
    fn fields_match_the_exact_distance() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../widgets/resources/IBMPlexSans-Text.ttf");
        let face = FontFace::from_data_and_index(HostBuf::from_file_mmap_or_read(path).unwrap(), 0).unwrap();
        let font = Font::new(FontId::from(1), face, 0.0, 0.0);
        let settings = raster::Settings::default();
        let mut msdfer = Msdfer::new(settings.msdfer);
        for (ch, px) in [('g', 32.0), ('M', 32.0), ('&', 40.0), ('C', 64.0)] {
            let glyph = font.face().with_ttf_parser_face(|face| face.glyph_index(ch)).unwrap().0;
            let outline = font.glyph_outline_rc(glyph).unwrap();
            let plan = raster::plan_outline_msdf(&font, glyph, px, &settings).unwrap();
            let field = raster::render_msdf(&mut msdfer, &outline, plan.dpxs_per_em, plan.key.size);
            let inner = plan.key.size - Size::from(2 * plan.padding);
            let transform = outline.rasterize_transform(plan.dpxs_per_em);
            let mut lines = Vec::new();
            for edge in Shape::from_outline(&outline).contours.iter().flat_map(|contour| &contour.edges) {
                let at = |t| transform_point_to_image(match edge.segment {
                    EdgeSegment::Linear { p0, p1 } => quadratic_point(p0, (p0 + Size::new(p1.x, p1.y)) / 2.0, p1, t),
                    EdgeSegment::Quadratic { p0, p1, p2 } => quadratic_point(p0, p1, p2, t),
                    EdgeSegment::Cubic { p0, p1, p2, p3 } => cubic_point(p0, p1, p2, p3, t),
                }, transform, inner.height);
                let cuts = if matches!(edge.segment, EdgeSegment::Linear { .. }) { 1 } else { 32 };
                lines.extend((0..cuts).map(|i| (at(i as f32 / cuts as f32), at((i + 1) as f32 / cuts as f32))));
            }
            for y in 0..plan.key.size.height {
                for x in 0..plan.key.size.width {
                    let pad = plan.padding as f32;
                    let point = Point::new(x as f32 - pad + 0.5, y as f32 - pad + 0.5);
                    let (mut distance, mut inside) = (f32::INFINITY, false);
                    for &(a, b) in &lines {
                        let (line, from) = (Vec2::from_points(a, b), Vec2::from_points(a, point));
                        let t = (from.dot(line) / line.dot(line).max(1e-12)).clamp(0.0, 1.0);
                        distance = distance.min(Vec2 { x: from.x - t * line.x, y: from.y - t * line.y }.length());
                        inside ^= (a.y > point.y) != (b.y > point.y) && point.x < a.x + (point.y - a.y) / line.y * line.x;
                    }
                    let signed = if inside { -distance } else { distance };
                    let expected = encode_sdf_distance(signed, settings.msdfer.radius, settings.msdfer.cutoff).to_bits();
                    let pixel = field[Point::new(x, y)];
                    assert!(pixel.a().abs_diff(expected) <= 1, "{ch} at {x},{y}: {} for {expected}", pixel.a());

                    let mut channels = [pixel.r(), pixel.g(), pixel.b()];
                    channels.sort_unstable();
                    let edge = encode_sdf_distance(0.0, settings.msdfer.radius, settings.msdfer.cutoff).to_bits();
                    assert!(distance < 0.05 || (channels[1] > edge) == inside, "{ch} at {x},{y}: {channels:?}, {signed} px");
                }
            }
        }
    }
}
