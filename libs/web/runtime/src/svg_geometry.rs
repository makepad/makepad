#![forbid(unsafe_code)]
//! Where the elements inside an `<svg>` are. To layout and paint an outermost `<svg>` is one
//! replaced box, so the rectangles, scroll targets and hit tests of the shapes, containers and
//! text in it come from here: from the DOM and the computed styles, when something asks.
//!
//! Computed styles hold what style sheets set. A presentation attribute (`fill`, `transform`,
//! `font-size`) counts where no style sheet sets the property on that element.

use crate::cssom_extra::geometry;
use crate::js_host::WebHost;
use crate::tree_build::{layout_id, Styles};
use makepad_svg::geometry::{ellipse_to_path, flatten_path, point_in_subpaths, rect_to_path, subpaths_bbox, Polyline};
use makepad_svg::path_data::parse_path_data;
use makepad_svg::path::PathCmd;
use makepad_svg::transform::{parse_transform, Transform2d};
use makepad_svg::values::{parse_len, parse_points, parse_preserve_aspect_ratio, parse_url_ref, parse_viewbox, viewbox_matrix, LenContext};
use makepad_svg::VectorPath;
use makepad_web_css::{
    resolve_transform_matrix, BackgroundPosition, ClipPath, ComputedStyle, Cursor, Display, InheritedStyle, LengthOrAuto,
    LengthPercentage, PointerEvents, PropId, ShapeRadius, TransformOp, TransformOrigin, Visibility,
};
use makepad_web_dom::{Dom, Namespace, NodeId, MAX_TREE_DEPTH};
use makepad_web_layout::shape_geometry::{css_clip, path_data, path_polygon};
use makepad_web_layout::transform_3d::{from_affine, mul4};
use makepad_web_layout::PaintableTree;
use makepad_web_net::Url;
use makepad_web_paint::{rounded_rect_sdf, shape_contains, SoftwareTextMeasurer};
use makepad_web_types::{BorderRadii, ClipShape, CursorKind, FixedTextMeasurer, FontSpec, Point, Rect, Size, TextMeasurer};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

/// The flattened shapes read last, so that a pointer over a map does not parse its paths on
/// every move. An entry answers only for the numbers or path data it was made from.
#[derive(Default)]
pub(crate) struct Outlines {
    svg: Option<NodeId>,
    shapes: HashMap<NodeId, Arc<Outline>>,
}

#[derive(Default)]
struct Outline {
    source: u64,
    /// Empty for a shape that does not render, such as a `<rect>` without a size.
    lines: Vec<Polyline>,
    bounds: Rect,
}

/// The box of an element in its user space, and the map from there to the coordinates of the
/// paint node `svg`, the outermost `<svg>` around it.
pub(crate) struct Placed {
    pub rect: Rect,
    pub svg: usize,
    pub place: Transform2d,
}

impl Placed {
    pub(crate) fn client_rect(&self, tree: &PaintableTree) -> Rect {
        let map = mul4(&geometry::to_viewport(tree, self.svg), &from_affine(self.place.to_array()));
        geometry::bounds(&map, self.rect)
    }

    /// The bounds of the box in the coordinates of the paint node.
    pub(crate) fn area(&self) -> Option<Rect> {
        map_rect(&self.place, self.rect)
    }
}

/// The value an attribute or a style sheet gives an inherited property.
enum Set<'a, T> {
    Attr(&'a str),
    Css(T),
}

/// A stretch of text on one baseline: its cells in the space `place` maps to the user space.
struct Run {
    owner: NodeId,
    node: NodeId,
    /// Which characters of the [`TextFlow`].
    chars: Range<usize>,
    rect: Rect,
    place: Transform2d,
}

/// The characters of a `<text>` as they are laid out, white space collapsed.
#[derive(Default)]
struct TextFlow {
    chars: Vec<char>,
    /// Where each starts in its text node, in UTF-16 units.
    at: Vec<usize>,
    /// Elements and text nodes in tree order, with the characters in them.
    elements: Vec<(NodeId, usize, usize)>,
    pieces: Vec<(NodeId, NodeId, usize, usize)>,
}

/// A run with what decides its place: whether `text-anchor` starts over at it, and the path it
/// stands on with that path's own transform.
struct Placing {
    run: Run,
    anchor: bool,
    path: Option<(Arc<Outline>, Transform2d)>,
}

/// What a basic shape or a path is made of.
struct Geometry<'a> {
    tag: &'a str,
    /// The lengths of a basic shape, in the order of its element's attributes.
    numbers: [f32; 6],
    /// The data of a path or the points of a polygon.
    data: &'a str,
}

impl Geometry<'_> {
    fn path(&self) -> VectorPath {
        let [a, b, c, d, e, f] = self.numbers;
        let mut path = VectorPath::new();
        match self.tag {
            "path" => parse_path_data(self.data, &mut path),
            "polyline" | "polygon" => {
                let mut points = parse_points(self.data).into_iter();
                if let Some((x, y)) = points.next() { path.move_to(x, y); }
                for (x, y) in points { path.line_to(x, y); }
                if self.tag == "polygon" { path.close(); }
            }
            "rect" => path = rect_to_path(a, b, c, d, if e.is_nan() { 0.0 } else { e }, if f.is_nan() { 0.0 } else { f }),
            "circle" => path = ellipse_to_path(a, b, c, c),
            "ellipse" => path = ellipse_to_path(a, b, c, d),
            _ => { path.move_to(a, b); path.line_to(c, d); }
        }
        path
    }
}

struct Reader<'a> {
    dom: &'a Dom,
    /// The address of the document, which the `url()`s of its own elements may spell out.
    url: &'a Url,
    styles: &'a Styles,
    tree: &'a PaintableTree,
    measurer: &'a mut dyn TextMeasurer,
    outlines: &'a mut Outlines,
    /// The `<use>` and `<clipPath>` elements being followed, innermost last.
    uses: Vec<NodeId>,
    depth: usize,
    /// Whether the units of the elements read are the sides of an object bounding box.
    box_units: bool,
}

fn svg_tag(dom: &Dom, n: NodeId) -> Option<&str> {
    dom.element_data(n).filter(|e| e.ns == Namespace::Svg).map(|e| e.tag.as_str())
}

/// The outermost `<svg>` around `n`, an SVG element inside one. `None` for anything else, such
/// as the outermost `<svg>` itself. O(1) for an element that is not SVG.
pub(crate) fn outer_svg(dom: &Dom, n: NodeId) -> Option<NodeId> {
    svg_tag(dom, n)?;
    let top = std::iter::successors(Some(n), |&a| dom.parent(a).filter(|&p| svg_tag(dom, p).is_some())).last()?;
    (top != n && svg_tag(dom, top) == Some("svg")).then_some(top)
}

/// `getBoundingClientRect()` of an element or a text node inside an `<svg>`.
pub(crate) fn client_rect(h: &mut WebHost, n: NodeId) -> Option<Rect> {
    Some(placed(h, n)?.client_rect(h.holder_tree(n)?))
}

/// The boxes of units `start..end` of a text node inside an `<svg>`, in its document's
/// viewport: one for each stretch set on its own, or the caret when they are equal. Empty for
/// any other text node, found in O(1).
pub(crate) fn text_rects(h: &mut WebHost, n: NodeId, start: usize, end: usize) -> Vec<Rect> {
    let Some(owner) = h.page.dom.parent(n) else { return Vec::new() };
    let Some(outer) = outer_svg(&h.page.dom, owner) else { return Vec::new() };
    read(h, outer, |r| {
        let (svg, text) = (r.tree.index_of(layout_id(outer))?, r.text_root(owner)?);
        let map = mul4(&geometry::to_viewport(r.tree, svg), &from_affine(r.place(text, outer)?.to_array()));
        Some(r.text_part(text, n, start..end).into_iter().map(|part| geometry::bounds(&map, part)).collect())
    }).unwrap_or_default()
}

pub(crate) fn placed(h: &mut WebHost, n: NodeId) -> Option<Placed> {
    let element = if h.page.dom.element_data(n).is_some() { n } else { h.page.dom.parent(n)? };
    let outer = outer_svg(&h.page.dom, element)?;
    read(h, outer, |r| r.placed(n, element, outer, false))
}

/// SVG clips affect the intersection rectangle, leaving the target's
/// bounding client rectangle and the size reported to ResizeObserver intact.
pub(crate) fn intersection(h: &mut WebHost, n: NodeId) -> Option<(Placed, Vec<Rect>)> {
    let outer = outer_svg(&h.page.dom, n)?;
    read(h, outer, |r| {
        let placed = r.placed(n, n, outer, true)?;
        let mut clips = Vec::new();
        let mut node = n;
        while node != outer {
            if let Some(clip) = r.clip_reference(node) {
                let rect = r.clip_bounds(node, clip).unwrap_or_default();
                let space = r.text_root(node).unwrap_or(node);
                let local = Placed { svg: placed.svg, rect, place: r.place(space, outer)? };
                clips.push(local.client_rect(r.tree));
            }
            node = r.dom.parent(node)?;
        }
        Some((placed, clips))
    })
}

/// ResizeObserver uses the SVG user-space box and the layout pass's actual
/// text metrics. An SVG viewport inside foreignObject has its own CSS box.
pub(crate) fn resize_box(h: &mut WebHost, n: NodeId, measurer: &mut dyn TextMeasurer) -> Option<Rect> {
    let outer = outer_svg(&h.page.dom, n)?;
    read_with(h, outer, Some(measurer), |r| {
        let parent = r.dom.parent(n)?;
        if r.tag(n) == "svg" && r.tag(parent) == "foreignObject" {
            r.place(parent, outer)?;
            let parent = r.bounds(parent)?;
            return Some(Rect::new(0., 0., r.length(n, "width", parent.width).unwrap_or(parent.width),
                r.length(n, "height", parent.height).unwrap_or(parent.height)));
        }
        Some(r.placed(n, n, outer, false)?.rect)
    })
}

/// Local ink of an inline SVG, whose descendants share a single CSS paint node.
/// Measure visible shapes separately so gaps in a group stay transparent.
pub(crate) fn ink(h: &WebHost, svg: NodeId, measurer: &mut dyn TextMeasurer) -> Vec<Rect> {
    let (Some(styles), Some(tree)) = (h.holder_styles(svg), h.holder_tree(svg)) else { return Vec::new() };
    let mut outlines = Outlines::default();
    let mut r = Reader { dom: &h.page.dom, url: h.active_doc_url(), styles, tree, measurer,
        outlines: &mut outlines, uses: Vec::new(), depth: 0, box_units: false };
    let Some(place) = r.content_space(svg) else { return Vec::new() };
    let mut ink = Ink { boxes: Vec::new(), sources: &h.page.svg_sources, filters: HashMap::new() };
    r.within(svg, |r, child| r.ink(child, &mut ink));
    ink.boxes.into_iter().filter_map(|b| map_rect(&place, b)).collect()
}

struct Ink<'a> {
    boxes: Vec<Rect>,
    sources: &'a HashMap<NodeId, String>,
    filters: HashMap<NodeId, Option<makepad_svg::SvgDocument>>,
}

/// The element a pointer at `pt`, in its document's viewport, is over when the box there is
/// that of the outermost `<svg>` `svg`: something drawn in it, topmost, or `None`.
pub(crate) fn element_at(h: &mut WebHost, svg: NodeId, pt: Point) -> Option<NodeId> {
    elements_at(h, svg, pt).into_iter().next()
}

/// The elements in the outermost `<svg>` `svg` under `pt`, topmost first. O(elements in it).
pub(crate) fn elements_at(h: &mut WebHost, svg: NodeId, pt: Point) -> Vec<NodeId> {
    let dom = &h.page.dom;
    if svg_tag(dom, svg) != Some("svg") || dom.first_child(svg).is_none() || outer_svg(dom, svg).is_some() {
        return Vec::new();
    }
    read(h, svg, |r| {
        let index = r.tree.index_of(layout_id(svg))?;
        let at = geometry::from_viewport(r.tree, index, pt)?;
        let at = apply(&r.content_space(svg)?.invert()?, at);
        let mut hits = Vec::new();
        for child in r.contents(svg).into_iter().rev() {
            r.hit(child, at, &mut hits);
        }
        Some(hits)
    }).unwrap_or_default()
}

/// Whether the `<clipPath>` named `id` in the tree of `n`, an element with a border box of
/// `size`, shows `at`, a point from the corner of that box. One that is not there clips nothing.
pub(crate) fn clip_shows(h: &mut WebHost, n: NodeId, id: &str, size: Size, at: Point) -> bool {
    let dom = &h.page.dom;
    let Some(clip) = clip_path_element(dom, n, id) else { return true };
    let Some(svg) = outer_svg(dom, clip) else { return true };
    read(h, svg, |r| {
        r.style(clip)?;
        let zoom = r.zoom(n);
        let boxed = Rect::new(0.0, 0.0, size.width / zoom, size.height / zoom);
        Some(r.clip_shows(clip, Some(boxed), Point::new(at.x / zoom, at.y / zoom)))
    }).unwrap_or(true)
}

fn clip_path_element(dom: &Dom, n: NodeId, id: &str) -> Option<NodeId> {
    dom.get_element_by_id(dom.subtree_root(n), id).filter(|&c| svg_tag(dom, c) == Some("clipPath"))
}

/// Whether the basic shape `shape` in the reference box `r` holds `p` (CSS Shapes 1 §3).
fn basic_shape_contains(shape: &ClipPath, r: Rect, p: Point) -> bool {
    let at = |pos: &BackgroundPosition| Point::new(r.x + pos.x.resolve(r.width), r.y + pos.y.resolve(r.height));
    let shape = match shape {
        ClipPath::None => return true,
        ClipPath::Inset { edges, radii } => {
            let (x, y) = (edges.left.resolve(r.width), edges.top.resolve(r.height));
            let (w, h) = (r.width - x - edges.right.resolve(r.width), r.height - y - edges.bottom.resolve(r.height));
            let inner = Rect::new(r.x + x, r.y + y, w.max(0.0), h.max(0.0));
            let [tl, tr, br, bl] = radii.each_ref().map(|c| c.resolve(inner.width).max(0.0));
            return inner.contains(p) && rounded_rect_sdf(p, inner, BorderRadii { tl, tr, br, bl }) <= 0.0;
        }
        ClipPath::Circle { r: radius, at: center } => {
            let c = at(center);
            let sides = [c.x - r.x, r.right() - c.x, c.y - r.y, r.bottom() - c.y].map(f32::abs);
            let radius = match radius {
                ShapeRadius::ClosestSide => sides.into_iter().fold(f32::INFINITY, f32::min),
                ShapeRadius::FarthestSide => sides.into_iter().fold(0.0, f32::max),
                ShapeRadius::Length(l) => l.resolve(r.width.hypot(r.height) / std::f32::consts::SQRT_2).max(0.0),
            };
            ClipShape::Ellipse { center: c, radii: Size::new(radius, radius) }
        }
        ClipPath::Ellipse { rx, ry, at: center } => {
            let c = at(center);
            let side = |radius: &ShapeRadius, a: f32, b: f32, basis: f32| match radius {
                ShapeRadius::ClosestSide => a.abs().min(b.abs()),
                ShapeRadius::FarthestSide => a.abs().max(b.abs()),
                ShapeRadius::Length(l) => l.resolve(basis).max(0.0),
            };
            let radii = Size::new(side(rx, c.x - r.x, r.right() - c.x, r.width), side(ry, c.y - r.y, r.bottom() - c.y, r.height));
            ClipShape::Ellipse { center: c, radii }
        }
        ClipPath::Polygon { even_odd, points } => ClipShape::Polygon {
            points: points.iter().map(|(x, y)| Point::new(r.x + x.resolve(r.width), r.y + y.resolve(r.height))).collect(),
            even_odd: *even_odd,
        },
    };
    shape_contains(&shape, p)
}

/// The pointer shown over `n`, an element inside an `<svg>`.
pub(crate) fn cursor(h: &WebHost, n: NodeId) -> CursorKind {
    let text = svg_tag(&h.page.dom, n).is_some_and(|t| t == "text" || is_text_content(t) && t != "a");
    match h.holder_styles(n).and_then(|s| s.elements.get(&n)).map_or(Cursor::Auto, |s| s.inherited.cursor) {
        Cursor::Auto if text => CursorKind::Text,
        Cursor::Auto | Cursor::Default => CursorKind::Default,
        Cursor::Pointer => CursorKind::Pointer,
        Cursor::Text => CursorKind::Text,
        Cursor::Move => CursorKind::Move,
        Cursor::Crosshair => CursorKind::Crosshair,
        Cursor::NotAllowed => CursorKind::NotAllowed,
    }
}

/// Runs `f` on the last layout of the document of `svg`.
fn read<R>(h: &mut WebHost, svg: NodeId, f: impl FnOnce(&mut Reader<'_>) -> Option<R>) -> Option<R> {
    read_with(h, svg, None, f)
}

fn read_with<R>(h: &mut WebHost, svg: NodeId, layout: Option<&mut dyn TextMeasurer>, f: impl FnOnce(&mut Reader<'_>) -> Option<R>) -> Option<R> {
    let mut outlines = std::mem::take(&mut h.paint_cache.svg_outlines);
    if outlines.svg != Some(svg) {
        outlines = Outlines { svg: Some(svg), shapes: HashMap::new() };
    }
    let run = |h: &WebHost, measurer: &mut dyn TextMeasurer| {
        let (styles, tree) = (h.holder_styles(svg)?, h.holder_tree(svg)?);
        f(&mut Reader { dom: &h.page.dom, url: h.active_doc_url(), styles, tree, measurer, outlines: &mut outlines, uses: Vec::new(), depth: 0, box_units: false })
    };
    let out = match layout {
        Some(measurer) => run(h, measurer),
        None => h.with_measurer(run),
    };
    h.paint_cache.svg_outlines = outlines;
    out
}

/// `css`, the `offset-path` of `n`, an element with a CSS box, as layout takes it when it is a
/// `url()`: the shape that names, from the corner of the coordinate box, or `path("m 0 0")` for
/// one that is not there (Motion Path 1 §2.1).
pub(crate) fn named_motion_path(dom: &Dom, styles: &Styles, url: &Url, measurer: &mut dyn TextMeasurer, n: NodeId, css: &str) -> Option<String> {
    let (named, coord_box) = url_target(css, url)?;
    let (tree, mut outlines) = (PaintableTree::default(), Outlines::default());
    let r = Reader { dom, url, styles, tree: &tree, measurer, outlines: &mut outlines, uses: Vec::new(), depth: 0, box_units: false };
    let zoom = r.zoom(n);
    let shape = r.named_shape(n, named).and_then(|shape| Some(r.geometry(shape, r.viewport(shape))?.path()));
    let Some(shape) = shape.filter(|path| !path.cmds.is_empty()) else { return Some("path(\"m 0 0\")".to_owned()) };
    let mut out = String::from("shape(");
    let at = |x: f32, y: f32| format!("{}px {}px", x * zoom, y * zoom);
    for (i, cmd) in shape.cmds.iter().enumerate() {
        out += &match *cmd {
            PathCmd::MoveTo(x, y) if i == 0 => format!("from {}", at(x, y)),
            PathCmd::MoveTo(x, y) => format!(", move to {}", at(x, y)),
            PathCmd::LineTo(x, y) => format!(", line to {}", at(x, y)),
            PathCmd::BezierTo(ax, ay, bx, by, x, y) => format!(", curve to {} with {} / {}", at(x, y), at(ax, ay), at(bx, by)),
            PathCmd::Close => ", close".to_owned(),
            PathCmd::Winding(_) => continue,
        };
    }
    Some(format!("{out}) {coord_box}").trim_end().to_owned())
}

/// The whole transform of `n`, an element in an `<svg>` of the page, when it follows a motion
/// path, which the SVG renderer does not know.
pub(crate) fn motion_transform(h: &WebHost, n: NodeId) -> Option<Transform2d> {
    h.styles.elements.get(&n)?.box_style.motion_path()?;
    let mut software = h.fonts.software.clone().map(|fonts| SoftwareTextMeasurer { fonts });
    let mut fixed = FixedTextMeasurer;
    let measurer: &mut dyn TextMeasurer = match &mut software { Some(faces) => faces, None => &mut fixed };
    let (url, mut outlines) = (h.active_doc_url(), Outlines::default());
    let mut r = Reader { dom: &h.page.dom, url, styles: &h.styles, tree: &h.paint_tree, measurer, outlines: &mut outlines, uses: Vec::new(), depth: 0, box_units: false };
    Some(r.transform(n))
}

/// The id that a `url()` at the start of `css` names in the document at `page`, `None` for an
/// element elsewhere, and what follows the `url()`.
fn url_target<'a>(css: &'a str, page: &Url) -> Option<(Option<String>, &'a str)> {
    let (inner, rest) = css.strip_prefix("url(")?.split_once(')')?;
    let inner = inner.trim().trim_matches(['"', '\'']);
    let named = match inner.strip_prefix('#') {
        Some(id) => Some(id.to_owned()),
        None => Url::parse_with_base(inner, page).ok().filter(|url| url.eq_excluding_fragment(page)).and_then(|url| url.fragment().map(str::to_owned)),
    };
    Some((named, rest.trim()))
}

fn apply(m: &Transform2d, p: Point) -> Point {
    let (x, y) = m.apply(p.x, p.y);
    Point::new(x, y)
}

/// `inner` first, then `outer`.
fn then(inner: &Transform2d, outer: &Transform2d) -> Transform2d {
    inner.then(outer)
}

/// The bounds of `r` mapped by `m`. Moving and scaling keep the size exact.
fn map_rect(m: &Transform2d, r: Rect) -> Option<Rect> {
    let out = if m.b == 0.0 && m.c == 0.0 {
        let (w, h) = (r.width * m.a, r.height * m.d);
        let (x, y) = (r.x * m.a + m.e, r.y * m.d + m.f);
        Rect::new(x + w.min(0.0), y + h.min(0.0), w.abs(), h.abs())
    } else {
        let corners = [(r.x, r.y), (r.right(), r.y), (r.right(), r.bottom()), (r.x, r.bottom())].map(|(x, y)| m.apply(x, y));
        let least = |f: fn(&(f32, f32)) -> f32| corners.iter().map(f).fold(f32::INFINITY, f32::min);
        let most = |f: fn(&(f32, f32)) -> f32| corners.iter().map(f).fold(f32::NEG_INFINITY, f32::max);
        let (x, y) = (least(|p| p.0), least(|p| p.1));
        Rect::new(x, y, most(|p| p.0) - x, most(|p| p.1) - y)
    };
    (out.x.is_finite() && out.y.is_finite() && out.width.is_finite() && out.height.is_finite()).then_some(out)
}

fn join(a: Option<Rect>, b: Rect) -> Rect {
    let Some(a) = a else { return b };
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect::new(x, y, a.right().max(b.right()) - x, a.bottom().max(b.bottom()) - y)
}

fn is_shape(tag: &str) -> bool {
    matches!(tag, "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "path")
}

/// A computed `<angle>`, 0 for none.
fn degrees(css: &str) -> f32 {
    css.trim().strip_suffix("deg").and_then(|n| n.parse().ok()).unwrap_or(0.0)
}

fn is_container(tag: &str) -> bool {
    matches!(tag, "g" | "a" | "svg" | "switch" | "symbol")
}

fn is_text_content(tag: &str) -> bool {
    matches!(tag, "tspan" | "textPath" | "a")
}

/// Whether the point `p` is on the stroke of `lines`, `half` to each side. Joins and caps are
/// round, but a butt cap ends square at the end of the line.
fn on_stroke(lines: &[Polyline], p: Point, half: f32, butt: bool) -> bool {
    lines.iter().any(|line| {
        let n = line.pts.len();
        let count = if line.closed { n } else { n.saturating_sub(1) };
        (0..count).any(|i| {
            let (a, b) = (line.pts[i], line.pts[(i + 1) % n]);
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let len = dx * dx + dy * dy;
            let t = if len > 0.0 { ((p.x - a[0]) * dx + (p.y - a[1]) * dy) / len } else { 0.0 };
            if butt && !line.closed && (i == 0 && t < 0.0 || i + 1 == count && t > 1.0) { return false; }
            let t = t.clamp(0.0, 1.0);
            let (ex, ey) = (p.x - a[0] - t * dx, p.y - a[1] - t * dy);
            ex * ex + ey * ey <= half * half
        })
    })
}

/// The point `at` along `lines`, and the direction there.
fn along(lines: &[Polyline], at: f32) -> Option<(f32, f32, f32)> {
    if at < 0.0 { return None; }
    walk(lines, at).filter(|&(_, past)| past == 0.0).map(|(place, _)| place)
}

/// [`along`], or for an `at` past the end of `lines` that end, and by how much it is past it.
fn walk(lines: &[Polyline], mut at: f32) -> Option<((f32, f32, f32), f32)> {
    let mut end = None;
    for line in lines {
        let n = line.pts.len();
        for i in 0..if line.closed { n } else { n.saturating_sub(1) } {
            let (a, b) = (line.pts[i], line.pts[(i + 1) % n]);
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let len = dx.hypot(dy);
            if len == 0.0 { continue; }
            let t = (at / len).min(1.0);
            let place = (a[0] + dx * t, a[1] + dy * t, dy.atan2(dx));
            if at <= len { return Some((place, 0.0)); }
            at -= len;
            end = Some(place);
        }
    }
    Some((end?, at))
}

fn path_length(lines: &[Polyline]) -> f32 {
    lines.iter().map(|line| {
        let n = line.pts.len();
        (0..if line.closed { n } else { n.saturating_sub(1) }).map(|i| {
            let (a, b) = (line.pts[i], line.pts[(i + 1) % n]);
            (b[0] - a[0]).hypot(b[1] - a[1])
        }).sum::<f32>()
    }).sum()
}

impl<'a> Reader<'a> {
    fn tag(&self, n: NodeId) -> &'a str {
        svg_tag(self.dom, n).unwrap_or("")
    }

    fn attr(&self, n: NodeId, name: &str) -> Option<&'a str> {
        self.dom.get_attr(n, name)
    }

    fn style(&self, n: NodeId) -> Option<&'a ComputedStyle> {
        self.styles.elements.get(&n)
    }

    /// The setting of an inherited property nearest to `n`.
    fn inherited<T: PartialEq>(&self, n: NodeId, attr: &str, css: impl Fn(&'a InheritedStyle) -> T) -> Option<Set<'a, T>> {
        let mut at = n;
        loop {
            let own = css(&self.style(at)?.inherited);
            let parent = self.dom.parent(at);
            if parent.and_then(|p| self.style(p)).is_some_and(|p| css(&p.inherited) != own) {
                return Some(Set::Css(own));
            }
            if let Some(v) = self.attr(at, attr).map(str::trim).filter(|v| *v != "inherit") {
                return Some(Set::Attr(v));
            }
            let Some(parent) = parent.filter(|&p| svg_tag(self.dom, p).is_some()) else { return Some(Set::Css(own)) };
            at = parent;
        }
    }

    /// [`Self::inherited`] for a property kept as text; `None` is the initial value.
    fn text_value(&self, n: NodeId, prop: PropId) -> Option<&'a str> {
        match self.inherited(n, prop.name(), |i| i.ext.as_ref().and_then(|e| e.extra(prop)))? {
            Set::Attr(v) => Some(v),
            Set::Css(v) => v,
        }
    }

    fn paints(&self, n: NodeId, prop: PropId) -> bool {
        self.text_value(n, prop).map_or(prop == PropId::Fill, |v| !v.eq_ignore_ascii_case("none"))
    }

    fn visible(&self, n: NodeId) -> bool {
        match self.inherited(n, "visibility", |i| i.visibility) {
            Some(Set::Attr(v)) => v.eq_ignore_ascii_case("visible"),
            Some(Set::Css(v)) => v == Visibility::Visible,
            None => true,
        }
    }

    fn pointer_events(&self, n: NodeId) -> PointerEvents {
        if self.style(n).is_some_and(crate::focus_js::is_inert_style) { return PointerEvents::None; }
        match self.inherited(n, "pointer-events", |i| i.pointer_events) {
            Some(Set::Css(v)) => v,
            Some(Set::Attr(v)) => match v.to_ascii_lowercase().as_str() {
                "none" => PointerEvents::None,
                "visiblefill" => PointerEvents::VisibleFill,
                "visiblestroke" => PointerEvents::VisibleStroke,
                "visible" => PointerEvents::Visible,
                "painted" => PointerEvents::Painted,
                "fill" => PointerEvents::Fill,
                "stroke" => PointerEvents::Stroke,
                "all" => PointerEvents::All,
                "bounding-box" => PointerEvents::BoundingBox,
                _ => PointerEvents::Auto,
            },
            None => PointerEvents::Auto,
        }
    }

    /// Whether the inside and the stroke of what `n` draws take the pointer (SVG 2 §15.6).
    fn targets(&self, n: NodeId) -> (bool, bool) {
        use PointerEvents as P;
        let events = self.pointer_events(n);
        if matches!(events, P::Auto | P::VisiblePainted | P::VisibleFill | P::VisibleStroke | P::Visible) && !self.visible(n) {
            return (false, false);
        }
        match events {
            P::Auto | P::VisiblePainted | P::Painted => (self.paints(n, PropId::Fill), self.paints(n, PropId::Stroke)),
            P::VisibleFill | P::Fill => (true, false),
            P::VisibleStroke | P::Stroke => (false, true),
            P::Visible | P::All => (true, true),
            P::None | P::BoundingBox => (false, false),
        }
    }

    fn rendered(&self, n: NodeId) -> bool {
        self.style(n).is_some_and(|s| s.box_style.display != Display::None) && self.attr(n, "display").map(str::trim) != Some("none")
    }

    fn font_size(&self, n: NodeId) -> f32 {
        let Some(style) = self.style(n) else { return 16.0 };
        let parent = self.dom.parent(n);
        let around = parent.filter(|&p| svg_tag(self.dom, p).is_some()).map(|p| self.font_size(p));
        let set = parent.and_then(|p| self.style(p)).is_some_and(|p| p.inherited.font_size != style.inherited.font_size);
        if set { return style.inherited.font_size; }
        let around = around.unwrap_or(style.inherited.font_size);
        let Some(size) = self.attr(n, "font-size").and_then(parse_len) else { return around };
        size.resolve_ctx(LenContext { basis: around, font_size: around, root_font_size: style.inherited.root_font_size })
    }

    fn font(&self, n: NodeId) -> FontSpec {
        let mut font = self.style(n).map(|s| s.inherited.font()).unwrap_or_default();
        if let Some(Set::Attr(v)) = self.inherited(n, "font-family", |i| &i.font_family) {
            font.families = v.split(',').map(|f| Arc::from(f.trim().trim_matches(['"', '\'']))).collect();
        }
        if let Some(Set::Attr(v)) = self.inherited(n, "font-weight", |i| i.font_weight) {
            font.weight = match v { "bold" => 700, "normal" => 400, v => v.parse().unwrap_or(font.weight) };
        }
        if let Some(Set::Attr(v)) = self.inherited(n, "font-style", |i| i.font_italic) {
            font.italic = v != "normal";
        }
        font.size_px = self.font_size(n);
        font
    }

    /// The length `name` in user units: the CSS property of that name, else the attribute.
    /// Percentages are of `basis`.
    fn length(&self, n: NodeId, name: &str, basis: f32) -> Option<f32> {
        let style = self.style(n)?;
        let set = match name {
            "width" | "height" => {
                let side = if name == "width" { &style.box_style.width } else { &style.box_style.height };
                if let LengthOrAuto::Length(l) = side { return Some(l.resolve(basis)); }
                None
            }
            _ => PropId::from_name(name).and_then(|p| style.box_style.ext.as_ref()?.extra(p)),
        };
        self.resolve(n, set.or_else(|| self.attr(n, name))?, basis)
    }

    fn resolve(&self, n: NodeId, length: &str, basis: f32) -> Option<f32> {
        let root = self.style(n).map_or(16.0, |s| s.inherited.root_font_size);
        let Some(length) = parse_len(length) else {
            let tokens = makepad_web_css::tokenize(length.trim());
            let [makepad_web_css::Token::Dimension { value, unit, .. }] = tokens.as_slice() else { return None };
            let ctx = makepad_web_css::LengthCtx {
                font_size: self.font_size(n), root_font_size: root, viewport_width: self.tree.viewport.width,
                viewport_height: self.tree.viewport.height, line_height: None,
            };
            return makepad_web_css::values::unit_to_px(*value, unit, &ctx);
        };
        // Only font units need the font, which is a walk up the tree.
        let font_size = if length.as_abs_px().is_some() { 0.0 } else { self.font_size(n) };
        Some(length.resolve_ctx(LenContext { basis, font_size, root_font_size: root }))
    }

    /// The viewport around `n` that its percentages are of, in its user units.
    fn viewport(&self, n: NodeId) -> Size {
        let mut at = self.dom.parent(n);
        while let Some(a) = at {
            if self.tag(a) == "svg" {
                if let Some(vb) = self.attr(a, "viewBox").and_then(parse_viewbox) { return Size::new(vb.width, vb.height); }
                return self.svg_size(a);
            }
            at = self.dom.parent(a);
        }
        Size::ZERO
    }

    /// The size of an `<svg>` or an instance of a `<symbol>`, in the units around it.
    fn svg_size(&self, svg: NodeId) -> Size {
        if let Some(node) = self.tree.find(layout_id(svg)) {
            let zoom = self.zoom(svg);
            return Size::new(node.content_box.width / zoom, node.content_box.height / zoom);
        }
        // A `<use>` sizes the `<svg>` or `<symbol>` it names, not the ones in that.
        let user = self.uses.last().copied().filter(|&u| self.used(u) == Some(svg));
        let around = self.viewport(user.unwrap_or(svg));
        let side = |name: &str, basis: f32| {
            user.and_then(|u| self.length(u, name, basis)).or_else(|| self.length(svg, name, basis)).unwrap_or(basis)
        };
        Size::new(side("width", around.width), side("height", around.height))
    }

    fn zoom(&self, n: NodeId) -> f32 {
        self.style(n).map_or(1.0, |s| s.inherited.effective_zoom() as f32).max(f32::MIN_POSITIVE)
    }

    /// The map from the user space in the outermost `<svg>` `svg` to the coordinates of its box.
    fn content_space(&self, svg: NodeId) -> Option<Transform2d> {
        let content = self.tree.find(layout_id(svg))?.content_box;
        let inside = match self.attr(svg, "viewBox").and_then(parse_viewbox) {
            Some(vb) => viewbox_matrix(&vb, content.width, content.height, parse_preserve_aspect_ratio(self.attr(svg, "preserveAspectRatio").unwrap_or(""))),
            None => Transform2d::scale(self.zoom(svg), self.zoom(svg)),
        };
        Some(then(&inside, &Transform2d::translate(content.x, content.y)))
    }

    /// The element's own transform, in the space around it.
    fn transform(&mut self, n: NodeId) -> Transform2d {
        let Some(style) = self.style(n) else { return Transform2d::identity() };
        // The attribute is the `transform` property: the other properties come around it.
        let attr = self.attr(n, "transform").filter(|_| style.box_style.fx.transform.is_empty()).map_or_else(Transform2d::identity, parse_transform);
        if !style.box_style.has_transform() { return attr; }
        let own_box = style.box_style.ext.as_ref().and_then(|e| e.extra(PropId::TransformBox)).is_some_and(|b| b != "view-box");
        let reference = if own_box { self.bounds(n).unwrap_or_default() } else {
            let view = self.viewport(n);
            Rect::new(0.0, 0.0, view.width, view.height)
        };
        // SVG elements turn about `0 0` unless a style sheet says otherwise; one that names
        // the box to turn in means its centre.
        let origin = &style.box_style.fx.transform_origin;
        let corner = TransformOrigin { x: LengthPercentage::Px(0.0), y: LengthPercentage::Px(0.0) };
        let origin = if !own_box && *origin == TransformOrigin::default() { &corner } else { origin };
        let motion = self.motion(n, origin, reference);
        let ops = style.box_style.transform_list_with_motion(motion.as_ref());
        let own = resolve_transform_matrix(&ops, origin, reference).map_or_else(Transform2d::identity, Transform2d::from_array);
        then(&attr, &own)
    }

    /// What a `path()` or `url()` motion path adds to the transform of `n` about `origin` in
    /// its reference box (Motion Path 1 §4). Both are in the user space around `n`.
    fn motion(&mut self, n: NodeId, origin: &TransformOrigin, reference: Rect) -> Option<TransformOp> {
        let ext = self.style(n)?.box_style.ext.as_ref()?;
        let css = ext.extra(PropId::OffsetPath).filter(|css| *css != "none")?;
        let outline = if let Some((named, _)) = url_target(css, self.url) {
            self.named_shape(n, named).and_then(|shape| self.outline(shape))
        } else {
            let (_, data) = path_data(&css[..=css.rfind(')')?], reference).filter(|_| css.starts_with("path("))?;
            let mut path = VectorPath::new();
            parse_path_data(&data, &mut path);
            Some(Arc::new(Outline { lines: flatten_path(&path, 0.01, usize::MAX), ..Outline::default() }))
        };
        let lines = outline.as_ref().map_or(&[][..], |o| &o.lines[..]);
        let total = path_length(lines);
        let at = ext.extra(PropId::OffsetDistance).and_then(|d| self.resolve(n, d, total)).unwrap_or(0.0);
        let at = if total > 0.0 && lines.last().is_some_and(|l| l.closed) { at.rem_euclid(total) } else { at.clamp(0.0, total) };
        let start = || lines.first().and_then(|l| l.pts.first()).map_or((0.0, 0.0, 0.0), |p| (p[0], p[1], 0.0));
        let (px, py, tangent) = walk(lines, at).map_or_else(start, |(place, _)| place);
        let rotate = ext.extra(PropId::OffsetRotate).unwrap_or("auto");
        let turn = match rotate.strip_prefix("auto") {
            Some(more) => tangent + degrees(more).to_radians(),
            None => degrees(rotate).to_radians(),
        };
        // Right angles keep the sides of a box on the axes.
        let [s, c] = [turn.sin(), turn.cos()].map(|v| if v.abs() < 1e-6 { 0.0 } else { v });
        let o = Point::new(reference.x + origin.x.resolve(reference.width), reference.y + origin.y.resolve(reference.height));
        let anchor = match ext.extra(PropId::OffsetAnchor).filter(|a| *a != "auto").and_then(|a| a.split_once(' ')) {
            Some((x, y)) => Point::new(reference.x + self.resolve(n, x, reference.width)?, reference.y + self.resolve(n, y, reference.height)?),
            None => o,
        };
        let (x, y) = (o.x - anchor.x, o.y - anchor.y);
        Some(TransformOp::Matrix([c, s, -s, c, px - o.x + c * x - s * y, py - o.y + s * x + c * y]))
    }

    /// The shape with the id `named` in the tree of `n`.
    fn named_shape(&self, n: NodeId, named: Option<String>) -> Option<NodeId> {
        self.dom.get_element_by_id(self.dom.subtree_root(n), &named?).filter(|&shape| is_shape(self.tag(shape)))
    }

    /// Where the contents of `n` are drawn in its own space: a nested `<svg>` and a `<use>`
    /// place them, a `viewBox` scales them.
    fn inside(&self, n: NodeId) -> Transform2d {
        let tag = self.tag(n);
        if !matches!(tag, "svg" | "symbol" | "use") { return Transform2d::identity(); }
        let view = self.viewport(n);
        let at = |name: &str, basis: f32| self.length(n, name, basis).unwrap_or(0.0);
        let offset = if tag == "symbol" { Transform2d::identity() } else { Transform2d::translate(at("x", view.width), at("y", view.height)) };
        let Some(vb) = self.attr(n, "viewBox").filter(|_| tag != "use").and_then(parse_viewbox) else { return offset };
        let size = self.svg_size(n);
        let par = parse_preserve_aspect_ratio(self.attr(n, "preserveAspectRatio").unwrap_or(""));
        then(&viewbox_matrix(&vb, size.width, size.height, par), &offset)
    }

    /// The map from the space the contents or the geometry of `n` use to the one around it.
    fn local(&mut self, n: NodeId) -> Transform2d {
        let inside = self.inside(n);
        then(&inside, &self.transform(n))
    }

    /// The map from the user space of `n` to the coordinates of the box of `outer`; `None`
    /// where nothing is drawn, as in `<defs>`.
    fn place(&mut self, n: NodeId, outer: NodeId) -> Option<Transform2d> {
        let mut m = Transform2d::identity();
        let mut at = n;
        while at != outer {
            let tag = self.tag(at);
            if tag == "symbol" || !self.rendered(at) || at != n && !is_container(tag) { return None; }
            m = then(&m, &self.local(at));
            at = self.dom.parent(at)?;
        }
        Some(then(&m, &self.content_space(outer)?))
    }

    fn placed(&mut self, n: NodeId, element: NodeId, outer: NodeId, stroked: bool) -> Option<Placed> {
        let svg = self.tree.index_of(layout_id(outer))?;
        let (rect, space) = match self.text_root(element) {
            Some(text) => (self.text_bounds(text, n)?, text),
            None => (self.extent(n, stroked)?, n),
        };
        Some(Placed { rect, svg, place: self.place(space, outer)? })
    }

    /// What `n` draws besides itself: the elements in a container, the target of a `<use>`.
    fn contents(&self, n: NodeId) -> Vec<NodeId> {
        if self.tag(n) == "use" {
            return self.used(n).filter(|_| !self.uses.contains(&n)).into_iter().collect();
        }
        self.dom.children(n).filter(|&c| matches!(self.tag(c),
            "g" | "a" | "svg" | "switch" | "use" | "text" | "image" | "foreignObject"
                | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "path") && self.rendered(c)).collect()
    }

    /// The element the `href` of a `<use>` or a `<textPath>` names.
    fn used(&self, n: NodeId) -> Option<NodeId> {
        let href = self.attr(n, "href").or_else(|| self.attr(n, "xlink:href"))?;
        let id = href.trim().strip_prefix('#')?;
        self.dom.get_element_by_id(self.dom.subtree_root(n), id)
    }

    /// Runs `f` on each of the contents of `n`, one level further in.
    fn within(&mut self, n: NodeId, mut f: impl FnMut(&mut Self, NodeId)) {
        if self.depth >= MAX_TREE_DEPTH { return; }
        let contents = self.contents(n);
        let user = self.tag(n) == "use";
        self.depth += 1;
        if user { self.uses.push(n); }
        for child in contents.into_iter().rev() { f(self, child); }
        if user { self.uses.pop(); }
        self.depth -= 1;
    }

    /// The box around what `n` draws, stroke left out, in its user space (`getBBox()`).
    fn bounds(&mut self, n: NodeId) -> Option<Rect> {
        self.extent(n, false)
    }

    fn stroke_width(&self, n: NodeId) -> f32 {
        self.text_value(n, PropId::StrokeWidth).and_then(|v| self.resolve(n, v, 0.0)).unwrap_or(1.0)
    }

    fn ink(&mut self, n: NodeId, ink: &mut Ink<'_>) {
        let Some(style) = self.style(n) else { return };
        if style.box_style.fx.opacity == 0. { return; }
        let first = ink.boxes.len();
        match self.tag(n) {
            tag if is_container(tag) || tag == "use" => self.within(n, |r, child| r.ink(child, ink)),
            "text" => {
                for run in self.text_runs(n, &self.text_flow(n)) {
                    if !self.visible(run.owner) { continue; }
                    let Some(mut rect) = map_rect(&run.place, run.rect) else { continue };
                    if run.owner != n {
                        let Some(span) = self.style(run.owner) else { continue };
                        if span.box_style.fx.opacity == 0. { continue; }
                        rect = makepad_web_paint::filtered_bounds(rect, &span.box_style.fx.filter);
                    }
                    ink.boxes.push(rect);
                }
            }
            tag if self.visible(n) && (!is_shape(tag) || self.paints(n, PropId::Fill) || self.paints(n, PropId::Stroke)) => {
                if let Some(b) = self.extent(n, true) { ink.boxes.push(b); }
            }
            _ => return,
        }
        if first == ink.boxes.len() { return; }
        let bs = &style.box_style;
        // A reference filter can move or generate pixels anywhere in its
        // region. Resolve local definitions once, only when referenced.
        let filter = bs.ext.as_deref().and_then(|e| e.filter_css.as_deref()).or_else(|| self.attr(n, "filter"));
        if let Some((Some(id), _)) = filter.and_then(|css| url_target(css, self.url)) {
            let outer = self.dom.get_element_by_id(self.dom.subtree_root(n), &id)
                .and_then(|f| outer_svg(self.dom, f));
            if let Some(svg) = outer {
                let doc = ink.filters.entry(svg).or_insert_with(|| {
                    makepad_svg::parse_svg_with(ink.sources.get(&svg)?, &makepad_svg::SvgParseOptions::web()).ok()
                });
                if let Some(def) = doc.as_ref().and_then(|d| d.defs.filter_defs.get(&id)) {
                    let view = self.viewport(n);
                    let bbox = self.bounds(n).unwrap_or_default();
                    ink.boxes.truncate(first);
                    ink.boxes.push(makepad_web_paint::software::svg_filter_region(def, bbox, (view.width, view.height)));
                }
            }
        }
        let clip = self.clip_reference(n).map(|id| self.clip_bounds(n, id).unwrap_or_default());
        let local = self.local(n);
        for b in &mut ink.boxes[first..] {
            if b.width <= 0. || b.height <= 0. { continue; }
            if !bs.fx.filter.is_empty() { *b = makepad_web_paint::filtered_bounds(*b, &bs.fx.filter); }
            if let Some(c) = clip {
                let (x, y) = (b.x.max(c.x), b.y.max(c.y));
                *b = Rect::new(x, y, (b.right().min(c.right()) - x).max(0.), (b.bottom().min(c.bottom()) - y).max(0.));
            }
            *b = map_rect(&local, *b).unwrap_or_default();
        }
    }

    /// [`Self::bounds`], or with `stroked` the stroke bounding box.
    fn extent(&mut self, n: NodeId, stroked: bool) -> Option<Rect> {
        match self.tag(n) {
            "text" => return self.text_bounds(n, n),
            "image" | "foreignObject" => {
                let view = self.viewport(n);
                let side = |name: &str, basis: f32| self.length(n, name, basis).unwrap_or(0.0);
                let r = Rect::new(side("x", view.width), side("y", view.height), side("width", view.width), side("height", view.height));
                return (r.width > 0.0 && r.height > 0.0).then_some(r);
            }
            tag if is_container(tag) || matches!(tag, "use" | "clipPath") => {}
            _ => {
                let b = self.outline(n)?.bounds;
                let half = if stroked && self.paints(n, PropId::Stroke) { self.stroke_width(n) * 0.5 } else { 0.0 };
                return Some(Rect::new(b.x - half, b.y - half, b.width + 2.0 * half, b.height + 2.0 * half));
            }
        }
        let mut all = None;
        self.within(n, |r, child| {
            if r.outline(child).is_some_and(|o| o.lines.is_empty()) { return; }
            let Some(own) = r.extent(child, stroked) else { return };
            let local = r.local(child);
            if let Some(b) = map_rect(&local, own) { all = Some(join(all, b)); }
        });
        all
    }

    /// What a basic shape or a path in the viewport `view` is made of; `None` for other elements.
    fn geometry(&self, n: NodeId, view: Size) -> Option<Geometry<'a>> {
        let tag = self.tag(n);
        if !is_shape(tag) { return None; }
        let mut numbers = [0.0f32; 6];
        let data = match tag {
            "path" => {
                let css = self.style(n).and_then(|s| s.box_style.ext.as_ref()?.extra(PropId::D))
                    .and_then(|d| d.strip_prefix("path(")?.strip_suffix(')')).map(|d| d.trim().trim_matches(['"', '\'']));
                css.or_else(|| self.attr(n, "d")).unwrap_or("")
            }
            "polyline" | "polygon" => self.attr(n, "points").unwrap_or(""),
            _ => {
                let diagonal = view.width.hypot(view.height) / std::f32::consts::SQRT_2;
                let names: &[&str] = match tag {
                    "rect" => &["x", "y", "width", "height", "rx", "ry"],
                    "circle" => &["cx", "cy", "r"],
                    "ellipse" => &["cx", "cy", "rx", "ry"],
                    _ => &["x1", "y1", "x2", "y2"],
                };
                for (v, name) in numbers.iter_mut().zip(names) {
                    let basis = match *name { "r" => diagonal, "x" | "width" | "cx" | "rx" | "x1" | "x2" => view.width, _ => view.height };
                    // A radius left out is as the other one.
                    *v = self.length(n, name, basis).unwrap_or(if matches!(*name, "rx" | "ry") { f32::NAN } else { 0.0 });
                }
                let (rx, ry) = if tag == "rect" { (4, 5) } else { (2, 3) };
                if matches!(tag, "rect" | "ellipse") {
                    if numbers[rx].is_nan() { numbers[rx] = numbers[ry]; }
                    if numbers[ry].is_nan() { numbers[ry] = numbers[rx]; }
                }
                ""
            }
        };
        Some(Geometry { tag, numbers, data })
    }

    /// The outline of a basic shape or a path; `None` for other elements.
    fn outline(&mut self, n: NodeId) -> Option<Arc<Outline>> {
        if !is_shape(self.tag(n)) { return None; }
        let view = self.viewport(n);
        let geometry = self.geometry(n, view)?;
        let Geometry { tag, numbers, data } = geometry;
        let mut source = DefaultHasher::new();
        // Curves are flat to a small part of the viewport.
        let tolerance = if self.box_units { 2e-4 } else { (view.width.max(view.height) / 8000.0).clamp(2e-4, 0.1) };
        (tag, data, numbers.map(f32::to_bits), tolerance.to_bits()).hash(&mut source);
        let source = source.finish();
        if let Some(known) = self.outlines.shapes.get(&n).filter(|o| o.source == source) { return Some(Arc::clone(known)); }
        let [a, b, c, d, ..] = numbers;
        let lines = flatten_path(&geometry.path(), tolerance, usize::MAX);
        let bounds = match tag {
            "rect" => Rect::new(a, b, c.max(0.0), d.max(0.0)),
            "circle" => Rect::new(a - c, b - c, 2.0 * c, 2.0 * c),
            "ellipse" if !lines.is_empty() => Rect::new(a - c, b - d, 2.0 * c, 2.0 * d),
            _ => subpaths_bbox(&lines).map_or(Rect::ZERO, |[x0, y0, x1, y1]| Rect::new(x0, y0, x1 - x0, y1 - y0)),
        };
        let outline = Arc::new(Outline { source, lines, bounds });
        self.outlines.shapes.insert(n, Arc::clone(&outline));
        Some(outline)
    }

    /// The elements under `p`, a point in the space around `n`: `n` and what it holds, the
    /// topmost first.
    fn hit(&mut self, n: NodeId, p: Point, out: &mut Vec<NodeId>) {
        let Some(own) = self.transform(n).invert() else { return };
        let p = apply(&own, p);
        let tag = self.tag(n);
        if !self.clip_contains(n, p) { return; }
        let found = out.len();
        if is_container(tag) || tag == "use" {
            let Some(inside) = self.inside(n).invert() else { return };
            if matches!(tag, "svg" | "symbol") && !self.viewport_contains(n, p) { return; }
            let p = apply(&inside, p);
            self.within(n, |r, child| r.hit(child, p, out));
            // What a `<use>` shows belongs to the `<use>`.
            if tag == "use" && out.len() > found {
                out.truncate(found);
                out.push(n);
            } else if self.pointer_events(n) == PointerEvents::BoundingBox && self.bounds(n).is_some_and(|b| b.contains(p)) {
                out.push(n);
            }
            return;
        }
        if tag == "text" {
            for run in self.text_runs(n, &self.text_flow(n)).into_iter().rev() {
                if out[found..].contains(&run.owner) || self.targets(run.owner) == (false, false) { continue; }
                if run.place.invert().is_some_and(|m| run.rect.contains(apply(&m, p))) { out.push(run.owner); }
            }
            if self.pointer_events(n) == PointerEvents::BoundingBox && self.bounds(n).is_some_and(|b| b.contains(p)) { out.push(n); }
            return;
        }
        let Some(outline) = self.outline(n) else {
            let visible = self.visible(n) || matches!(self.pointer_events(n), PointerEvents::Painted | PointerEvents::Fill | PointerEvents::All | PointerEvents::BoundingBox);
            if visible && self.pointer_events(n) != PointerEvents::None && self.bounds(n).is_some_and(|b| b.contains(p)) { out.push(n); }
            return;
        };
        // The bounds settle most shapes without their styles; a stroke reaches past them.
        let b = outline.bounds;
        let inside = p.x >= b.x && p.x <= b.right() && p.y >= b.y && p.y <= b.bottom();
        let (fill, stroke) = if outline.lines.is_empty() { return } else { self.targets(n) };
        let even_odd = || self.text_value(n, PropId::FillRule).is_some_and(|v| v.eq_ignore_ascii_case("evenodd"));
        let hit = fill && inside && point_in_subpaths(p.x, p.y, &outline.lines, even_odd())
            || stroke && {
                let half = self.stroke_width(n) * 0.5;
                let near = p.x >= b.x - half && p.x <= b.right() + half && p.y >= b.y - half && p.y <= b.bottom() + half;
                near && on_stroke(&outline.lines, p, half, self.text_value(n, PropId::StrokeLinecap).is_none_or(|v| v == "butt"))
            }
            || inside && self.pointer_events(n) == PointerEvents::BoundingBox;
        if hit { out.push(n); }
    }

    /// Whether the viewport of a nested `<svg>` or of an instance of a `<symbol>` shows `p`.
    fn viewport_contains(&self, n: NodeId, p: Point) -> bool {
        // The initial value of `overflow` is no setting: these clip unless told not to.
        if self.attr(n, "overflow").map(str::trim) == Some("visible") { return true; }
        let view = self.viewport(n);
        let at = |name: &str, basis: f32| if self.tag(n) == "symbol" { 0.0 } else { self.length(n, name, basis).unwrap_or(0.0) };
        let size = self.svg_size(n);
        Rect::new(at("x", view.width), at("y", view.height), size.width, size.height).contains(p)
    }

    fn clip_text(&self, n: NodeId) -> &'a str {
        let Some(style) = self.style(n) else { return "" };
        let bs = &style.box_style;
        let set = bs.ext.as_ref().and_then(|e| e.extra(PropId::ClipPath));
        set.or_else(|| self.attr(n, "clip-path").filter(|_| bs.fx.clip_path == ClipPath::None)).unwrap_or("").trim()
    }

    fn clip_reference(&self, n: NodeId) -> Option<NodeId> {
        clip_path_element(self.dom, n, &parse_url_ref(self.clip_text(n))?)
    }

    fn clip_bounds(&mut self, n: NodeId, clip: NodeId) -> Option<Rect> {
        let box_units = self.attr(clip, "clipPathUnits") == Some("objectBoundingBox");
        let outer = std::mem::replace(&mut self.box_units, box_units);
        let bounds = self.bounds(clip);
        self.box_units = outer;
        let mut rect = bounds?;
        if box_units {
            let b = self.bounds(n)?;
            rect = Rect::new(b.x + rect.x * b.width, b.y + rect.y * b.height, rect.width * b.width, rect.height * b.height);
        }
        map_rect(&self.transform(clip), rect)
    }

    /// Whether the `clip-path` of `n`, if any, shows `p`, a point of its user space.
    fn clip_contains(&mut self, n: NodeId, p: Point) -> bool {
        let Some(style) = self.style(n) else { return true };
        let shape = &style.box_style.fx.clip_path;
        let text = self.clip_text(n);
        if let Some(id) = parse_url_ref(text) {
            let Some(clip) = clip_path_element(self.dom, n, &id) else { return true };
            let boxed = self.bounds(n);
            return self.clip_shows(clip, boxed, p);
        }
        // CSS Masking 1 §8.1: the box a shape is in. SVG elements have no edges, so those of a
        // CSS box stand for the fill and the stroke bounding box.
        let (function, named) = text.rsplit_once(')').map_or(("", text), |(f, named)| (&text[..f.len() + 1], named.trim()));
        let is_box = matches!(named, "border-box" | "padding-box" | "content-box" | "margin-box" | "fill-box" | "stroke-box" | "view-box");
        if function.is_empty() && !is_box && *shape == ClipPath::None { return true; }
        let reference = match named {
            "view-box" => {
                let view = self.viewport(n);
                Some(Rect::new(0.0, 0.0, view.width, view.height))
            }
            _ => self.extent(n, !matches!(named, "fill-box" | "content-box" | "padding-box")),
        };
        let Some(reference) = reference else { return false };
        if *shape != ClipPath::None { return basic_shape_contains(shape, reference, p); }
        match path_data(function, Rect::new(0.0, 0.0, reference.width, reference.height)) {
            Some((even_odd, data)) => {
                let points = path_polygon(&data, Point::new(reference.x, reference.y));
                shape_contains(&ClipShape::Polygon { points, even_odd }, p)
            }
            None if function.is_empty() => reference.contains(p),
            None => css_clip(function, reference).is_none_or(|shape| shape_contains(&shape, p)),
        }
    }

    /// Whether `clip`, a `<clipPath>`, shows `p`, a point in the user space of the element with
    /// the object bounding box `boxed` it clips.
    fn clip_shows(&mut self, clip: NodeId, boxed: Option<Rect>, p: Point) -> bool {
        if self.uses.contains(&clip) { return true; }
        self.uses.push(clip);
        let around = self.attr(clip, "clip-path").and_then(parse_url_ref).and_then(|id| clip_path_element(self.dom, clip, &id));
        let shown = around.is_none_or(|around| self.clip_shows(around, boxed, p)) && self.clip_shape_shows(clip, boxed, p);
        self.uses.pop();
        shown
    }

    /// [`Self::clip_shows`] for the shapes in `clip` alone.
    fn clip_shape_shows(&mut self, clip: NodeId, boxed: Option<Rect>, p: Point) -> bool {
        let Some(own) = self.transform(clip).invert() else { return false };
        let mut p = apply(&own, p);
        let box_units = self.attr(clip, "clipPathUnits") == Some("objectBoundingBox");
        if box_units {
            let Some(b) = boxed.filter(|b| b.width > 0.0 && b.height > 0.0) else { return false };
            p = Point::new((p.x - b.x) / b.width, (p.y - b.y) / b.height);
        }
        let outer = std::mem::replace(&mut self.box_units, box_units);
        let shown = self.contents_clip(clip, p);
        self.box_units = outer;
        shown
    }

    /// Whether one of the contents of `n`, a `<clipPath>` or a `<use>` in one, shows `p` as the
    /// shape of a clip.
    fn contents_clip(&mut self, n: NodeId, p: Point) -> bool {
        let mut shown = false;
        self.within(n, |r, child| {
            if shown || !r.visible(child) { return; }
            let Some(own) = r.transform(child).invert() else { return };
            let p = apply(&own, p);
            if !r.clip_contains(child, p) { return; }
            shown = match r.tag(child) {
                "use" => r.inside(child).invert().is_some_and(|m| r.contents_clip(child, apply(&m, p))),
                "text" => r.text_runs(child, &r.text_flow(child)).into_iter()
                    .any(|run| run.place.invert().is_some_and(|m| run.rect.contains(apply(&m, p)))),
                _ => {
                    let even_odd = r.text_value(child, PropId::ClipRule).is_some_and(|v| v.eq_ignore_ascii_case("evenodd"));
                    r.outline(child).is_some_and(|o| point_in_subpaths(p.x, p.y, &o.lines, even_odd))
                }
            };
        });
        shown
    }

    /// The `<text>` whose layout places `n`, itself or an element in it.
    fn text_root(&self, n: NodeId) -> Option<NodeId> {
        std::iter::successors(Some(n), |&a| self.dom.parent(a).filter(|_| is_text_content(self.tag(a))))
            .find(|&a| self.tag(a) == "text")
    }

    /// The box around the text of `part`, an element or text node in `text`, or that itself.
    fn text_bounds(&mut self, text: NodeId, part: NodeId) -> Option<Rect> {
        let mut all = None;
        for run in self.text_runs(text, &self.text_flow(text)) {
            if part != text && run.node != part && run.owner != part && !self.dom.ancestors(run.owner).any(|a| a == part) { continue; }
            if let Some(r) = map_rect(&run.place, run.rect) { all = Some(join(all, r)); }
        }
        all
    }

    /// The boxes of the `units` of the text node `part` in `text`, one for each run, or the
    /// caret when there are none.
    fn text_part(&mut self, text: NodeId, part: NodeId, units: Range<usize>) -> Vec<Rect> {
        let flow = self.text_flow(text);
        let mut rects = Vec::new();
        for run in self.text_runs(text, &flow).into_iter().filter(|run| run.node == part) {
            let before = |unit: usize| run.chars.start + flow.at[run.chars.clone()].partition_point(|&at| at < unit);
            let (first, last) = (before(units.start), before(units.end));
            if first == last && !units.is_empty() { continue; }
            let font = self.font(run.owner);
            let mut reach = |to: usize| self.measurer.measure_width(&font, &flow.chars[run.chars.start..to].iter().collect::<String>());
            let from = reach(first);
            let width = if last == run.chars.end { run.rect.width } else { reach(last) } - from;
            rects.extend(map_rect(&run.place, Rect::new(run.rect.x + from, run.rect.y, width, run.rect.height)));
            if units.is_empty() && last < run.chars.end { break; }
        }
        // A caret between two runs is at the start of the second.
        if units.is_empty() { rects.drain(..rects.len().saturating_sub(1)); }
        rects
    }

    fn text_flow(&self, text: NodeId) -> TextFlow {
        let mut flow = TextFlow::default();
        self.flow(text, &mut flow);
        flow
    }

    fn flow(&self, n: NodeId, flow: &mut TextFlow) {
        let at = flow.elements.len();
        flow.elements.push((n, flow.chars.len(), 0));
        let keep = std::iter::successors(Some(n), |&a| self.dom.parent(a)).find_map(|a| self.attr(a, "xml:space")) == Some("preserve");
        for child in self.dom.children(n) {
            let start = flow.chars.len();
            if let Some(text) = self.dom.character_data(child).filter(|_| self.dom.node(child).is_some_and(|c| c.is_text())) {
                let mut at = 0;
                for c in text.chars() {
                    let unit = at;
                    at += c.len_utf16();
                    let space = matches!(c, ' ' | '\n' | '\t' | '\r');
                    if space && !keep && flow.chars.last().is_none_or(|&l| l == ' ') { continue; }
                    flow.chars.push(if space { ' ' } else { c });
                    flow.at.push(unit);
                }
                flow.pieces.push((n, child, start, flow.chars.len()));
            } else if is_text_content(self.tag(child)) && self.rendered(child) {
                self.flow(child, flow);
            }
        }
        if self.tag(n) == "text" && !keep && flow.chars.last() == Some(&' ') {
            flow.chars.pop();
            flow.at.pop();
        }
        flow.elements[at].2 = flow.chars.len();
    }

    /// Lays the text of a `<text>` out as SVG 2 §11.5 does for horizontal text: `x`, `y`,
    /// `dx` and `dy` move single characters, `text-anchor` aligns each stretch that starts at
    /// a given position, and a `<textPath>` sets its characters along a path.
    fn text_runs(&mut self, text: NodeId, flow: &TextFlow) -> Vec<Run> {
        let total = flow.chars.len();
        let view = self.viewport(text);
        // Per character, the `x`, `y`, `dx` and `dy` set for it, inner elements last.
        let mut moves = vec![[None::<f32>; 4]; total];
        for &(n, start, end) in &flow.elements {
            for (k, (name, basis)) in [("x", view.width), ("y", view.height), ("dx", view.width), ("dy", view.height)].into_iter().enumerate() {
                let Some(list) = self.attr(n, name) else { continue };
                let values = list.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|v| !v.is_empty());
                for (slot, v) in moves[start.min(total)..end.min(total)].iter_mut().zip(values) {
                    slot[k] = self.resolve(n, v, basis);
                }
            }
        }
        let mut runs: Vec<Placing> = Vec::new();
        let (mut x, mut y) = (0.0f32, 0.0f32);
        for &(owner, node, start, end) in &flow.pieces {
            let font = self.font(owner);
            let metrics = self.measurer.font_metrics(&font);
            let height = metrics.ascent + metrics.descent;
            let above = match self.text_value(owner, PropId::DominantBaseline).unwrap_or("") {
                "central" | "middle" => height * 0.5,
                "hanging" | "text-top" | "text-before-edge" => 0.0,
                "text-bottom" | "ideographic" | "text-after-edge" => height,
                _ => metrics.ascent,
            };
            let along_path = std::iter::successors(Some(owner), |&a| self.dom.parent(a).filter(|_| a != text)).find(|&a| self.tag(a) == "textPath");
            let target = along_path.and_then(|t| self.used(t));
            let path = target.and_then(|t| Some((self.outline(t)?, self.transform(t))));
            if along_path.is_some() && path.is_none() { continue; }
            let end = end.min(total);
            let mut from = start;
            while from < end {
                let to = if path.is_some() { from + 1 } else {
                    (from + 1..end).find(|&i| moves[i].iter().any(Option::is_some)).unwrap_or(end)
                };
                let [at_x, at_y, dx, dy] = moves[from];
                let mut anchor = at_x.is_some() || at_y.is_some() || runs.is_empty();
                if let Some((outline, _)) = path.as_ref().filter(|_| flow.elements.iter().any(|&(n, s, _)| Some(n) == along_path && s == from)) {
                    let offset = along_path.and_then(|t| self.resolve(t, self.attr(t, "startOffset")?, path_length(&outline.lines)));
                    (x, y, anchor) = (offset.unwrap_or(0.0), 0.0, true);
                }
                x = at_x.unwrap_or(x) + dx.unwrap_or(0.0);
                y = if path.is_some() { y } else { at_y.unwrap_or(y) } + dy.unwrap_or(0.0);
                let shown: String = flow.chars[from..to].iter().collect();
                let width = self.measurer.measure_width(&font, &shown);
                let run = Run { owner, node, chars: from..to, rect: Rect::new(x, y - above, width, height), place: Transform2d::identity() };
                runs.push(Placing { run, anchor, path: path.clone() });
                x += width;
                from = to;
            }
        }
        let mut first = 0;
        while first < runs.len() {
            let end = (first + 1..runs.len()).find(|&i| runs[i].anchor).unwrap_or(runs.len());
            let width = runs[end - 1].run.rect.right() - runs[first].run.rect.x;
            let shift = match self.text_value(runs[first].run.owner, PropId::TextAnchor).unwrap_or("") {
                "middle" => width * -0.5,
                "end" => -width,
                _ => 0.0,
            };
            for placing in &mut runs[first..end] { placing.run.rect.x += shift; }
            first = end;
        }
        runs.into_iter().filter_map(|Placing { mut run, path, .. }| {
            let Some((path, turn)) = path else { return Some(run) };
            // A character stands on the path with its middle, and not at all past its ends.
            let half = run.rect.width * 0.5;
            let (px, py, angle) = along(&path.lines, run.rect.x + half)?;
            run.rect.x = -half;
            run.place = then(&then(&Transform2d::rotate(angle), &Transform2d::translate(px, py)), &turn);
            Some(run)
        }).collect()
    }
}
