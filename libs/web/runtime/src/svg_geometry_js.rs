#![forbid(unsafe_code)]
//! SVG 2 geometry for script: `SVGGraphicsElement` (boxes and matrices), `SVGGeometryElement`
//! (lengths along and points in a shape), `SVGTextContentElement` (characters) and the box
//! queries and factories of `SVGSVGElement`.
//!
//! Every answer is worked out from the element's computed style and attributes, so it needs no
//! box: content a page skips or never renders has geometry too. Nothing is cached; a call costs
//! O(segments) for a shape, O(characters) for text and O(subtree) for a container.

use crate::cssom_extra::geometry::{deserialize, dom_rect, fragments};
use crate::cssom_js::{element_style, svg_reference_box, svg_viewport, with_engine};
use crate::dom_adapter::DomElement;
use crate::js_host::{accessor, arg, method, prop, host_parts, with_host, HostClass, WebHost};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_svg::geometry::{dash_subpaths, ellipse_to_path, expand_stroke_outline, flatten_path, point_in_subpaths, rect_to_path, Polyline};
use makepad_svg::path_data::parse_path_data;
use makepad_svg::values::{parse_len, parse_points, parse_preserve_aspect_ratio, parse_viewbox, viewbox_matrix, LenContext};
use makepad_svg::{LineCap, LineJoin, VectorPath};
use makepad_web_css::{
    map_point, mul_affine, parse_inline_style, resolve_transform_matrix, ContainerScope, Display, LengthPercentage,
    PropId, ShadowStyleCtx, TransformOrigin, WhiteSpace,
};
use makepad_web_dom::{Namespace, NodeData, NodeId};
use makepad_web_types::{FixedTextMeasurer, FontSpec, Point, Rect, TextMeasurer};

type Affine = [f32; 6];
const IDENTITY: Affine = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

// ----- lengths and properties -----

/// What percentages in a length attribute or property are of (SVG 2 §8.9).
#[derive(Clone, Copy)]
pub(crate) enum Basis { X, Y, Diagonal }

impl Basis {
    pub(crate) fn of(name: &str) -> Self {
        match name {
            "x" | "x1" | "x2" | "cx" | "dx" | "fx" | "rx" | "width" => Self::X,
            "y" | "y1" | "y2" | "cy" | "dy" | "fy" | "ry" | "height" => Self::Y,
            _ => Self::Diagonal,
        }
    }

    fn size(self, viewport: Option<(f32, f32)>) -> f32 {
        let (w, h) = viewport.unwrap_or_default();
        match self {
            Self::X => w,
            Self::Y => h,
            Self::Diagonal => ((w * w + h * h) / 2.0).sqrt(),
        }
    }
}

/// The length `text` in px for `n`: a number of user units, or a CSS length whose font, viewport
/// and container units resolve on `n` and whose percentages are of `basis`. `None` when invalid.
pub(crate) fn length(h: &WebHost, n: NodeId, text: &str, basis: Basis) -> Option<f32> {
    let text = text.trim();
    if let Ok(v) = text.parse::<f32>() {
        return v.is_finite().then_some(v);
    }
    let size = || basis.size(svg_viewport(h, n));
    if let Some(v) = text.strip_suffix("px").and_then(|v| v.parse::<f32>().ok()) {
        return v.is_finite().then_some(v);
    }
    if let Some(v) = text.strip_suffix('%').and_then(|v| v.parse::<f32>().ok()) {
        return Some(v / 100.0 * size()).filter(|v| v.is_finite());
    }
    // The cascade resolves the rest, as the value of a property that takes any length.
    let decls = parse_inline_style(&format!("font-size:{}px!important;margin-left:{text}!important", font(h, n).size_px));
    if decls.len() != 2 { return None; }
    let dom = &h.page.dom;
    let parent = dom.parent(n).and_then(|p| element_style(h, p));
    let ancestors = crate::tree_build::container_ancestors_for(h, n);
    let style = with_engine(h, n, |engine| engine.compute_style_scoped_cq(DomElement::scoped(dom, n), parent.as_ref(), &decls,
        h.media_ctx(), None, ShadowStyleCtx::default(), ContainerScope { ancestors: &ancestors }));
    style.box_style.margin.left.resolve(size()).filter(|v| v.is_finite())
}

/// The font of `n`: where no rule sets a part of it, its presentation attribute does, or else
/// the element around it.
fn font(h: &WebHost, n: NodeId) -> FontSpec {
    let dom = &h.page.dom;
    let Some(style) = element_style(h, n) else { return FontSpec::default() };
    let mut font = style.inherited.font();
    let Some((p, parent)) = dom.parent(n).and_then(|p| Some((p, element_style(h, p)?.inherited.font()))) else { return font };
    let around = if svg_parent(h, n).is_some() { self::font(h, p) } else { parent.clone() };
    let attr = |name| dom.element_data(n).and_then(|e| e.attr(name)).map(str::trim);
    if font.size_px == parent.size_px {
        let units = LenContext { basis: around.size_px, font_size: around.size_px, root_font_size: style.inherited.root_font_size };
        font.size_px = attr("font-size").and_then(parse_len).map_or(around.size_px, |size| size.resolve_ctx(units));
    }
    if font.families == parent.families {
        font.families = attr("font-family").map_or(around.families, |list| {
            list.split(',').filter_map(makepad_web_css::parse_font_family_name).map(Into::into).collect()
        });
    }
    if font.weight == parent.weight {
        font.weight = match attr("font-weight") {
            Some("bold") => 700,
            Some("normal") => 400,
            v => v.and_then(|v| v.parse().ok()).unwrap_or(around.weight),
        };
    }
    if font.italic == parent.italic {
        font.italic = attr("font-style").map_or(around.italic, |v| v != "normal");
    }
    font
}

/// The computed value of the SVG property `id` where a rule sets it, else the presentation
/// attribute of `n`, or of the nearest element above it when `inherits`.
fn property(h: &WebHost, n: NodeId, id: PropId, inherits: bool) -> Option<String> {
    let dom = &h.page.dom;
    let style = element_style(h, n)?;
    let set = if inherits { style.inherited.ext.as_ref().and_then(|e| e.extra(id)) } else { style.box_style.ext.as_ref().and_then(|e| e.extra(id)) };
    if let Some(v) = set { return Some(v.to_owned()); }
    std::iter::successors(Some(n), |&a| dom.parent(a).filter(|_| inherits))
        .map_while(|a| dom.element_data(a).filter(|e| e.ns == Namespace::Svg))
        .find_map(|e| e.attr(id.name()).map(str::to_owned))
}

/// A geometry property (SVG 2 §7) of `n` in px; `None` for `auto`, an invalid value or none.
fn geometry(h: &WebHost, n: NodeId, id: PropId) -> Option<f32> {
    let basis = Basis::of(id.name());
    let side = match id {
        PropId::Width => element_style(h, n).map(|s| s.box_style.width.clone()),
        PropId::Height => element_style(h, n).map(|s| s.box_style.height.clone()),
        _ => return length(h, n, &property(h, n, id, false)?, basis),
    };
    side.filter(|v| !v.is_auto()).and_then(|v| v.resolve(basis.size(svg_viewport(h, n))))
        .or_else(|| length(h, n, h.page.dom.element_data(n)?.attr(id.name())?, basis))
}

fn attribute(h: &WebHost, n: NodeId, name: &str) -> Option<f32> {
    length(h, n, h.page.dom.element_data(n)?.attr(name)?, Basis::of(name))
}

// ----- shapes -----

/// The equivalent path of a shape element (SVG 2 §10), in its own user space.
fn shape(h: &WebHost, n: NodeId) -> Option<VectorPath> {
    let e = h.page.dom.element_data(n).filter(|e| e.ns == Namespace::Svg)?;
    let at = |id| geometry(h, n, id).unwrap_or(0.0);
    // One `auto` radius takes the other's value.
    let radii = || {
        let (rx, ry) = (geometry(h, n, PropId::Rx), geometry(h, n, PropId::Ry));
        (rx.or(ry).unwrap_or(0.0), ry.or(rx).unwrap_or(0.0))
    };
    let mut path = VectorPath::new();
    match e.tag.as_str() {
        "path" => {
            let d = property(h, n, PropId::D, false)?;
            let d = d.strip_prefix("path(\"").and_then(|d| d.strip_suffix("\")")).unwrap_or(&d);
            parse_path_data(d, &mut path);
        }
        "rect" => {
            let (rx, ry) = radii();
            path = rect_to_path(at(PropId::X), at(PropId::Y), at(PropId::Width), at(PropId::Height), rx, ry);
        }
        "circle" => path = ellipse_to_path(at(PropId::Cx), at(PropId::Cy), at(PropId::R), at(PropId::R)),
        "ellipse" => {
            let (rx, ry) = radii();
            path = ellipse_to_path(at(PropId::Cx), at(PropId::Cy), rx, ry);
        }
        "line" => {
            let at = |name| attribute(h, n, name).unwrap_or(0.0);
            path.move_to(at("x1"), at("y1"));
            path.line_to(at("x2"), at("y2"));
        }
        tag @ ("polyline" | "polygon") => {
            for (i, (x, y)) in parse_points(e.attr("points").unwrap_or("")).into_iter().enumerate() {
                if i == 0 { path.move_to(x, y) } else { path.line_to(x, y) }
            }
            if tag == "polygon" { path.close(); }
        }
        _ => return None,
    }
    Some(path)
}

fn outline(h: &WebHost, n: NodeId) -> Option<Vec<Polyline>> {
    Some(flatten_path(&shape(h, n)?, 0.002, usize::MAX))
}

/// The area the stroke of `lines` covers, with the stroke properties of `n` (§13.5).
fn stroke_area(h: &WebHost, n: NodeId, lines: &[Polyline]) -> Vec<Polyline> {
    let value = |id| property(h, n, id, true);
    let len = |id| value(id).and_then(|v| length(h, n, &v, Basis::Diagonal));
    let dashes: Vec<f32> = value(PropId::StrokeDasharray).filter(|v| v != "none").map_or_else(Vec::new, |v| {
        v.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|s| !s.is_empty())
            .filter_map(|s| length(h, n, s, Basis::Diagonal)).collect()
    });
    let cap = match value(PropId::StrokeLinecap).as_deref() {
        Some("round") => LineCap::Round,
        Some("square") => LineCap::Square,
        _ => LineCap::Butt,
    };
    let join = match value(PropId::StrokeLinejoin).as_deref() {
        Some("round") => LineJoin::Round,
        Some("bevel") => LineJoin::Bevel,
        _ => LineJoin::Miter,
    };
    let limit = value(PropId::StrokeMiterlimit).and_then(|v| v.trim().parse().ok()).unwrap_or(4.0);
    let width = len(PropId::StrokeWidth).unwrap_or(1.0);
    let dashed;
    let lines = if dashes.is_empty() { lines } else {
        dashed = dash_subpaths(lines, &dashes, len(PropId::StrokeDashoffset).unwrap_or(0.0));
        &dashed
    };
    expand_stroke_outline(lines, width / 2.0, cap, join, limit)
}

/// The segments of `lines` with their lengths, a closed line's last one included.
fn segments(lines: &[Polyline]) -> impl Iterator<Item = ([f64; 2], [f64; 2], f64)> + '_ {
    lines.iter().flat_map(|l| {
        let end = l.pts.len() - usize::from(!l.closed && !l.pts.is_empty());
        (0..end).map(move |i| {
            let [a, b] = [l.pts[i], l.pts[(i + 1) % l.pts.len()]].map(|p| p.map(f64::from));
            (a, b, (b[0] - a[0]).hypot(b[1] - a[1]))
        })
    })
}

/// The point `at` along `lines`, and the direction there in radians. `None` for no lines.
fn point_along(lines: &[Polyline], mut at: f64) -> Option<([f64; 2], f64)> {
    let mut last = lines.iter().find_map(|l| l.pts.first()).map(|p| (p.map(f64::from), 0.0))?;
    for (a, b, len) in segments(lines).filter(|s| s.2 > 0.0) {
        let angle = (b[1] - a[1]).atan2(b[0] - a[0]);
        if at <= len {
            let t = at.max(0.0) / len;
            return Some(([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t], angle));
        }
        at -= len;
        last = (b, angle);
    }
    Some(last)
}

// ----- text -----

/// One addressable character of a text element (§11.1.1).
struct Glyph {
    /// UTF-16 units it stands for.
    units: usize,
    /// The start of its baseline.
    at: [f64; 2],
    advance: f64,
    ascent: f64,
    descent: f64,
    angle: f64,
}

impl Glyph {
    /// The baseline point `along` it, `up` above it.
    fn point(&self, along: f64, up: f64) -> [f64; 2] {
        let (s, c) = self.angle.sin_cos();
        [self.at[0] + along * c + up * s, self.at[1] + along * s - up * c]
    }

    fn corners(&self) -> [[f64; 2]; 4] {
        [self.point(0.0, self.ascent), self.point(self.advance, self.ascent), self.point(self.advance, -self.descent), self.point(0.0, -self.descent)]
    }

    fn contains(&self, p: [f64; 2]) -> bool {
        let (s, c) = self.angle.sin_cos();
        let (dx, dy) = (p[0] - self.at[0], p[1] - self.at[1]);
        let (along, down) = (dx * c + dy * s, dy * c - dx * s);
        (0.0..=self.advance).contains(&along) && (-self.ascent..=self.descent).contains(&down)
    }
}

/// The per-character position lists of one text content element.
struct Positions { first: usize, lists: [Vec<f32>; 4] }

struct TextWalk<'a> {
    h: &'a WebHost,
    measurer: Box<dyn TextMeasurer>,
    glyphs: Vec<Glyph>,
    positions: Vec<Positions>,
    pen: [f64; 2],
    /// Where the current anchored chunk starts, and its `text-anchor` factor.
    chunk: (usize, f64),
    /// Collapsible white space was the last character.
    after_space: bool,
}

/// The characters of the `<text>` element around `n`, laid out on one line (§11.5), and the range
/// of those inside `n`.
fn text_glyphs(h: &WebHost, n: NodeId) -> Option<(Vec<Glyph>, std::ops::Range<usize>)> {
    let dom = &h.page.dom;
    let root = std::iter::once(n).chain(dom.ancestors(n))
        .find(|&a| dom.element_data(a).is_some_and(|e| e.ns == Namespace::Svg && e.tag == "text"))?;
    let measurer: Box<dyn TextMeasurer> = match h.fonts.software.clone() {
        Some(fonts) => Box::new(makepad_web_paint::SoftwareTextMeasurer { fonts }),
        None => Box::new(FixedTextMeasurer),
    };
    let mut walk = TextWalk { h, measurer, glyphs: Vec::new(), positions: Vec::new(), pen: [0.0; 2], chunk: (0, 0.0), after_space: true };
    let mut range = 0..0;
    walk.element(root, n, &mut range);
    walk.anchor_chunk();
    // White space at the end collapses away with the line.
    if walk.after_space && range.end == walk.glyphs.len() && walk.glyphs.pop().is_some() {
        range.end = walk.glyphs.len();
        range.start = range.start.min(range.end);
    }
    Some((walk.glyphs, range))
}

impl TextWalk<'_> {
    fn element(&mut self, n: NodeId, wanted: NodeId, range: &mut std::ops::Range<usize>) {
        let h = self.h;
        let Some(style) = element_style(h, n).filter(|s| s.box_style.display != Display::None) else { return };
        let Some(e) = h.page.dom.element_data(n) else { return };
        let first = self.glyphs.len();
        let lists = ["x", "y", "dx", "dy"].map(|name| e.attr(name).map_or_else(Vec::new, |v| {
            v.split(|c: char| c == ',' || c.is_ascii_whitespace()).filter(|s| !s.is_empty())
                .map_while(|s| length(h, n, s, Basis::of(name))).collect()
        }));
        self.positions.push(Positions { first, lists });
        let font = font(h, n);
        let keep = matches!(style.inherited.white_space, WhiteSpace::Pre | WhiteSpace::PreWrap | WhiteSpace::BreakSpaces);
        let children: Vec<NodeId> = h.page.dom.children(n).collect();
        for c in children {
            match h.page.dom.node(c).map(|d| &d.data) {
                Some(NodeData::Text(t)) => self.text(n, t, &font, keep),
                Some(NodeData::Element(_)) => self.element(c, wanted, range),
                _ => {}
            }
        }
        self.positions.pop();
        if e.tag == "textPath" { self.follow_path(n, first); }
        if n == wanted { *range = first..self.glyphs.len(); }
    }

    fn text(&mut self, element: NodeId, text: &str, font: &FontSpec, keep: bool) {
        let metrics = self.measurer.font_metrics(font);
        // Kerning reaches across the letters of a word, so each advance is what its letter adds.
        let (mut word, mut width) = (String::new(), 0.0);
        for ch in text.chars() {
            let space = matches!(ch, ' ' | '\t' | '\n' | '\r');
            if space && !keep && std::mem::replace(&mut self.after_space, true) { continue; }
            self.after_space = space && !keep;
            if space { (word, width) = (String::new(), 0.0); }
            word.push(if space { ' ' } else { ch });
            let total = f64::from(self.measurer.measure_width(font, &word));
            let advance = total - std::mem::replace(&mut width, total);
            if space { (word, width) = (String::new(), 0.0); }
            self.place(element);
            self.glyphs.push(Glyph {
                units: ch.len_utf16(), at: self.pen, advance,
                ascent: metrics.ascent.into(), descent: metrics.descent.into(), angle: 0.0,
            });
            self.pen[0] += advance;
        }
    }

    /// Moves the pen to where the next character's attributes put it: an absolute position of the
    /// innermost element that has one for it, which starts a new chunk, then the offsets.
    fn place(&mut self, element: NodeId) {
        let k = self.glyphs.len();
        let value = |list: usize| self.positions.iter().rev().find_map(|p| p.lists[list].get(k - p.first)).map(|&v| f64::from(v));
        let (at, by) = ([value(0), value(1)], [value(2), value(3)]);
        if k == 0 || at.iter().any(Option::is_some) {
            self.anchor_chunk();
            let factor = match property(self.h, element, PropId::TextAnchor, true).as_deref() {
                Some("middle") => 0.5,
                Some("end") => 1.0,
                _ => 0.0,
            };
            self.chunk = (k, factor);
        }
        for axis in 0..2 {
            self.pen[axis] = at[axis].unwrap_or(self.pen[axis]) + by[axis].unwrap_or(0.0);
        }
    }

    fn anchor_chunk(&mut self) {
        let (start, factor) = self.chunk;
        let Some((first, last)) = self.glyphs[start.min(self.glyphs.len())..].first().zip(self.glyphs.last()) else { return };
        let shift = factor * (last.at[0] + last.advance - first.at[0]);
        for g in &mut self.glyphs[start..] { g.at[0] -= shift; }
    }

    /// Moves the characters from `first` on onto the path a `<textPath>` names (§11.8.3): each
    /// sits with the middle of its advance on the path.
    fn follow_path(&mut self, n: NodeId, first: usize) {
        let h = self.h;
        let dom = &h.page.dom;
        let target = crate::web_apis::svg_link(h, n)
            .and_then(|href| dom.get_element_by_id(dom.subtree_root(n), href.trim().strip_prefix('#')?));
        let Some(lines) = target.and_then(|t| {
            let m = transform(h, t);
            let mut lines = outline(h, t)?;
            for p in lines.iter_mut().flat_map(|l| &mut l.pts) {
                let q = map_point(m, Point::new(p[0], p[1]));
                *p = [q.x, q.y];
            }
            Some(lines)
        }) else { return };
        let total: f64 = segments(&lines).map(|s| s.2).sum();
        let start = dom.element_data(n).and_then(|e| e.attr("startOffset")).map_or(0.0, |v| match v.trim().strip_suffix('%') {
            Some(p) => p.parse::<f64>().map_or(0.0, |p| p / 100.0 * total),
            None => length(h, n, v, Basis::Diagonal).map_or(0.0, f64::from),
        });
        let Some(origin) = self.glyphs.get(first).map(|g| g.at[0]) else { return };
        for g in &mut self.glyphs[first..] {
            let half = g.advance / 2.0;
            let Some((mid, angle)) = point_along(&lines, start + g.at[0] - origin + half) else { return };
            let (s, c) = angle.sin_cos();
            let rise = -g.at[1];
            (g.at, g.angle) = ([mid[0] - half * c - rise * s, mid[1] - half * s + rise * c], angle);
        }
    }
}

// ----- boxes and matrices -----

/// The smallest rectangle around some points.
#[derive(Clone, Copy)]
struct Bounds([f32; 4]);

impl Bounds {
    fn around(points: impl IntoIterator<Item = [f32; 2]>) -> Option<Self> {
        points.into_iter().fold(None, |b: Option<Self>, [x, y]| {
            let Bounds([l, t, r, e]) = b.unwrap_or(Self([x, y, x, y]));
            Some(Self([l.min(x), t.min(y), r.max(x), e.max(y)]))
        })
    }

    fn corners(self) -> [[f32; 2]; 4] {
        let [l, t, r, b] = self.0;
        [[l, t], [r, t], [r, b], [l, b]]
    }

    fn mapped(self, m: Affine) -> Self {
        let corners = self.corners().map(|[x, y]| { let p = map_point(m, Point::new(x, y)); [p.x, p.y] });
        Self::around(corners).unwrap_or(self)
    }

    fn rect(self) -> Rect {
        let [l, t, r, b] = self.0;
        Rect::new(l, t, r - l, b - t)
    }
}

/// The transform of an SVG element from its user space to its parent's (§8.5).
fn transform(h: &WebHost, n: NodeId) -> Affine {
    let Some(style) = element_style(h, n) else { return IDENTITY };
    if !style.box_style.has_transform() {
        let attr = h.page.dom.element_data(n).and_then(|e| e.attr("transform"));
        return attr.map_or(IDENTITY, |t| makepad_svg::transform::parse_transform(t).to_array());
    }
    let reference = svg_reference_box(h, n, &style).unwrap_or(Rect::ZERO);
    // Without a box of its own an element's initial origin is its user space's.
    let set = &style.box_style.fx.transform_origin;
    let zero = TransformOrigin { x: LengthPercentage::ZERO, y: LengthPercentage::ZERO };
    let origin = if *set == TransformOrigin::default() { &zero } else { set };
    resolve_transform_matrix(&style.box_style.transform_list(), origin, reference).unwrap_or(IDENTITY)
}

/// The map from the user space an `<svg>` makes for its content to its viewport's.
fn view_box(h: &WebHost, svg: NodeId) -> Affine {
    let Some(e) = h.page.dom.element_data(svg) else { return IDENTITY };
    let Some(vb) = e.attr("viewBox").and_then(parse_viewbox) else { return IDENTITY };
    let size = h.paint_tree.find(crate::tree_build::layout_id(svg)).map(|l| (l.content_box.width, l.content_box.height))
        .or_else(|| geometry(h, svg, PropId::Width).zip(geometry(h, svg, PropId::Height)));
    let Some((w, height)) = size else { return IDENTITY };
    viewbox_matrix(&vb, w, height, parse_preserve_aspect_ratio(e.attr("preserveAspectRatio").unwrap_or(""))).to_array()
}

fn svg_parent(h: &WebHost, n: NodeId) -> Option<NodeId> {
    h.page.dom.parent(n).filter(|&p| h.page.dom.element_data(p).is_some_and(|e| e.ns == Namespace::Svg && e.tag != "foreignObject"))
}

fn is_svg_root(h: &WebHost, n: NodeId) -> bool {
    h.page.dom.element_data(n).is_some_and(|e| e.ns == Namespace::Svg && e.tag == "svg")
}

/// The map from the user space of `n` to its parent's, or of an outermost `<svg>` to its content box.
fn to_parent(h: &WebHost, n: NodeId) -> Affine {
    if !is_svg_root(h, n) { return transform(h, n); }
    if svg_parent(h, n).is_none() { return view_box(h, n); }
    let at = |id| geometry(h, n, id).unwrap_or(0.0);
    mul_affine(mul_affine(transform(h, n), [1.0, 0.0, 0.0, 1.0, at(PropId::X), at(PropId::Y)]), view_box(h, n))
}

/// The box of `n` in its own user space (§8.10): the fill geometry, with the stroke when asked.
/// `uses` holds the `<use>` elements being expanded, which a cycle of references stops at.
fn bounds(h: &WebHost, n: NodeId, stroke: bool, uses: &mut Vec<NodeId>) -> Option<Bounds> {
    let dom = &h.page.dom;
    let e = dom.element_data(n).filter(|e| e.ns == Namespace::Svg)?;
    let points = |lines: &[Polyline]| Bounds::around(lines.iter().flat_map(|l| l.pts.iter().copied()));
    let at = |id| geometry(h, n, id).unwrap_or(0.0);
    match e.tag.as_str() {
        "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" => {
            let lines = outline(h, n)?;
            let painted = stroke && property(h, n, PropId::Stroke, true).is_some_and(|v| v != "none");
            let area = if painted { stroke_area(h, n, &lines) } else { Vec::new() };
            points(&area).or_else(|| points(&lines))
        }
        "image" | "foreignObject" => {
            let (x, y) = (at(PropId::X), at(PropId::Y));
            Some(Bounds([x, y, x + at(PropId::Width), y + at(PropId::Height)]))
        }
        "text" | "tspan" | "textPath" => {
            let (glyphs, range) = text_glyphs(h, n)?;
            Bounds::around(glyphs[range].iter().flat_map(Glyph::corners).map(|p| p.map(|v| v as f32)))
        }
        "use" => {
            let target = crate::web_apis::svg_link(h, n)
                .and_then(|href| dom.get_element_by_id(dom.subtree_root(n), href.trim().strip_prefix('#')?))?;
            if uses.contains(&n) { return None; }
            uses.push(n);
            let found = bounds(h, target, stroke, uses);
            uses.pop();
            Some(found?.mapped(mul_affine([1.0, 0.0, 0.0, 1.0, at(PropId::X), at(PropId::Y)], to_parent(h, target))))
        }
        "g" | "a" | "svg" | "switch" | "symbol" => {
            let boxes: Vec<[f32; 2]> = dom.children(n).filter(|&c| renders(h, c))
                .filter_map(|c| Some(bounds(h, c, stroke, uses)?.mapped(to_parent(h, c)).corners())).flatten().collect();
            Bounds::around(boxes)
        }
        _ => None,
    }
}

fn renders(h: &WebHost, n: NodeId) -> bool {
    h.page.dom.element_data(n).is_some_and(|e| e.tag != "symbol")
        && element_style(h, n).is_some_and(|s| s.box_style.display != Display::None)
}

/// The map from the user space of `n` to its nearest viewport's, or to the screen's.
fn matrix(h: &mut WebHost, n: NodeId, screen: bool) -> Affine {
    let (mut m, mut at) = (to_parent(h, n), n);
    while screen || !is_svg_root(h, at) {
        let Some(p) = svg_parent(h, at) else { break };
        m = mul_affine(to_parent(h, p), m);
        at = p;
    }
    if !screen { return m; }
    let Some((content, page)) = fragments(h, at, "content").and_then(|f| f.first().copied()) else { return m };
    let page = [page[0], page[1], page[4], page[5], page[12], page[13]].map(|v| v as f32);
    mul_affine(mul_affine(page, [1.0, 0.0, 0.0, 1.0, content.x, content.y]), m)
}

// ----- bindings -----

/// Runs `f` with the SVG element `t` after the pending style and layout work.
fn read<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, NodeId) -> JsResult<R>) -> JsResult<R> {
    let (vm, h) = host_parts(cx)?;
    let n = h.node(vm, t, HostClass::Node)?;
    if h.page.dom.element_data(n).is_none_or(|e| e.ns != Namespace::Svg) {
        return Err(vm.type_error("Expected an SVG element"));
    }
    h.ensure_layout_for_js();
    f(vm, h, n)
}

/// The members `names` of a dictionary argument, zero where it has none.
fn members<const N: usize>(cx: &mut JsContext, v: JsValue, names: [&str; N]) -> JsResult<[f32; N]> {
    let mut out = [0.0; N];
    if v.is_undefined() || v.is_null() { return Ok(out); }
    for (slot, name) in out.iter_mut().zip(names) {
        let member = prop(cx, v, name)?;
        if !member.is_undefined() { *slot = cx.to_number(member)? as f32; }
    }
    Ok(out)
}

fn to_point(cx: &mut JsContext, x: f64, y: f64) -> JsResult<JsValue> {
    deserialize(cx, 1, &[x, y, 0.0, 1.0])
}

fn to_matrix(cx: &mut JsContext, [a, b, c, d, e, f]: Affine) -> JsResult<JsValue> {
    deserialize(cx, 6, &[1.0, a, b, c, d, e, f].map(f64::from))
}

/// `getIntersectionList`, `getEnclosureList`, `checkIntersection` and `checkEnclosure`: whether the
/// painted box of `n` meets, or is inside, `[x, y, width, height]` in the user space of `svg` (§5.12).
fn meets(h: &WebHost, svg: NodeId, n: NodeId, [x, y, width, height]: [f32; 4], inside: bool) -> bool {
    let mut m = to_parent(h, n);
    let mut at = n;
    while let Some(p) = svg_parent(h, at).filter(|&p| p != svg) {
        m = mul_affine(to_parent(h, p), m);
        at = p;
    }
    if !std::iter::once(n).chain(h.page.dom.ancestors(n)).take_while(|&a| a != svg).all(|a| renders(h, a)) { return false; }
    let Some(Bounds([l, t, r, b])) = bounds(h, n, true, &mut Vec::new()).map(|b| b.mapped(m)) else { return false };
    if inside { l >= x && t >= y && r <= x + width && b <= y + height } else { l < x + width && x < r && t < y + height && y < b }
}

fn listed(cx: &mut JsContext, t: JsValue, a: &[JsValue], inside: bool) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 2)?;
    let rect = members(cx, a[0], ["x", "y", "width", "height"])?;
    read(cx, t, |vm, h, svg| {
        let scope = if a[1].is_null() || a[1].is_undefined() { svg } else { h.node(vm, a[1], HostClass::Node)? };
        let dom = &h.page.dom;
        let found = dom.descendants(scope).filter(|&n| dom.contains(svg, n) && n != svg)
            .filter(|&n| dom.element_data(n).is_some_and(|e| e.ns == Namespace::Svg && matches!(e.tag.as_str(),
                "path" | "rect" | "circle" | "ellipse" | "line" | "polyline" | "polygon" | "image" | "text" | "use")))
            .filter(|&n| meets(h, svg, n, rect, inside)).collect();
        Ok(crate::collections_js::wrap_node_list(vm, h, found))
    })
}

fn checked(cx: &mut JsContext, t: JsValue, a: &[JsValue], inside: bool) -> JsResult<JsValue> {
    crate::dom_bindings::require_args(cx, a, 2)?;
    let rect = members(cx, a[1], ["x", "y", "width", "height"])?;
    read(cx, t, |vm, h, svg| {
        let n = h.node(vm, a[0], HostClass::Node)?;
        Ok(JsValue::from_bool(n != svg && h.page.dom.contains(svg, n) && meets(h, svg, n, rect, inside)))
    })
}

/// The characters of the text content element `t`.
fn glyphs(cx: &mut JsContext, t: JsValue) -> JsResult<Vec<Glyph>> {
    read(cx, t, |_, h, n| Ok(text_glyphs(h, n).map_or_else(Vec::new, |(mut all, range)| all.drain(range).collect())))
}

/// The character at the UTF-16 index `a[0]`.
fn glyph_at(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<Glyph> {
    crate::dom_bindings::require_args(cx, a, 1)?;
    let mut index = cx.to_uint32(a[0])? as usize;
    for g in glyphs(cx, t)? {
        if index < g.units { return Ok(g); }
        index -= g.units;
    }
    with_host(cx, |vm, h| Err(h.dom_exception(vm, "IndexSizeError", "The character index is out of range")))
}

pub(crate) fn install(vm: &mut Vm, h: &WebHost) {
    let Some(svg) = h.try_bootstrap_root_proto("SVGElement") else { return };
    for name in ["ownerSVGElement", "viewportElement"] {
        accessor(vm, svg, name, Some(|cx, t, _| with_host(cx, |vm, h| {
            let n = h.node(vm, t, HostClass::Node)?;
            let viewport = std::iter::successors(svg_parent(h, n), |&p| svg_parent(h, p)).find(|&p| is_svg_root(h, p));
            Ok(match viewport { Some(p) => h.wrap_node(vm, p), None => JsValue::NULL })
        })), None);
    }

    let graphics = h.bootstrap_root_proto("SVGGraphicsElement");
    method(vm, graphics, "getBBox", 0, |cx, t, a| {
        let [stroke] = match arg(a, 0) {
            v if v.is_object() => { let v = prop(cx, v, "stroke")?; [cx.vm.truthy(v)] }
            _ => [false],
        };
        let r = read(cx, t, |_, h, n| Ok(bounds(h, n, stroke, &mut Vec::new()).map_or(Rect::ZERO, Bounds::rect)))?;
        dom_rect(cx, r)
    });
    method(vm, graphics, "getCTM", 0, |cx, t, _| { let m = read(cx, t, |_, h, n| Ok(matrix(h, n, false)))?; to_matrix(cx, m) });
    method(vm, graphics, "getScreenCTM", 0, |cx, t, _| { let m = read(cx, t, |_, h, n| Ok(matrix(h, n, true)))?; to_matrix(cx, m) });

    let shapes = h.bootstrap_root_proto("SVGGeometryElement");
    method(vm, shapes, "getTotalLength", 0, |cx, t, _| read(cx, t, |_, h, n| {
        Ok(JsValue::number(segments(&outline(h, n).unwrap_or_default()).map(|s| s.2).sum::<f64>() as f32 as f64))
    }));
    method(vm, shapes, "getPointAtLength", 1, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 1)?;
        let at = crate::js_host::idl_num(cx, a[0], true, "The distance")?;
        let [x, y] = read(cx, t, |vm, h, n| match point_along(&outline(h, n).unwrap_or_default(), at) {
            Some((p, _)) => Ok(p),
            None => Err(h.dom_exception(vm, "InvalidStateError", "The element has no path")),
        })?;
        to_point(cx, x, y)
    });
    method(vm, shapes, "isPointInFill", 0, |cx, t, a| {
        let [x, y] = members(cx, arg(a, 0), ["x", "y"])?;
        read(cx, t, |_, h, n| {
            let even_odd = property(h, n, PropId::FillRule, true).as_deref() == Some("evenodd");
            Ok(JsValue::from_bool(point_in_subpaths(x, y, &outline(h, n).unwrap_or_default(), even_odd)))
        })
    });
    method(vm, shapes, "isPointInStroke", 0, |cx, t, a| {
        let [x, y] = members(cx, arg(a, 0), ["x", "y"])?;
        read(cx, t, |_, h, n| {
            let area = stroke_area(h, n, &outline(h, n).unwrap_or_default());
            Ok(JsValue::from_bool(point_in_subpaths(x, y, &area, false)))
        })
    });

    let text = h.bootstrap_root_proto("SVGTextContentElement");
    method(vm, text, "getNumberOfChars", 0, |cx, t, _| {
        Ok(JsValue::number(glyphs(cx, t)?.iter().map(|g| g.units).sum::<usize>() as f64))
    });
    method(vm, text, "getComputedTextLength", 0, |cx, t, _| {
        Ok(JsValue::number(glyphs(cx, t)?.iter().map(|g| g.advance).sum::<f64>() as f32 as f64))
    });
    method(vm, text, "getSubStringLength", 2, |cx, t, a| {
        crate::dom_bindings::require_args(cx, a, 2)?;
        let (first, count) = (cx.to_uint32(a[0])? as usize, cx.to_uint32(a[1])? as usize);
        glyph_at(cx, t, &a[..1])?;
        let mut index = 0;
        let within = glyphs(cx, t)?.into_iter().filter(|g| {
            let at = index;
            index += g.units;
            at >= first && at - first < count
        });
        Ok(JsValue::number(within.map(|g| g.advance).sum::<f64>() as f32 as f64))
    });
    method(vm, text, "getStartPositionOfChar", 1, |cx, t, a| { let g = glyph_at(cx, t, a)?; to_point(cx, g.at[0], g.at[1]) });
    method(vm, text, "getEndPositionOfChar", 1, |cx, t, a| { let g = glyph_at(cx, t, a)?; let [x, y] = g.point(g.advance, 0.0); to_point(cx, x, y) });
    method(vm, text, "getExtentOfChar", 1, |cx, t, a| {
        let corners = glyph_at(cx, t, a)?.corners().map(|p| p.map(|v| v as f32));
        dom_rect(cx, Bounds::around(corners).map_or(Rect::ZERO, Bounds::rect))
    });
    method(vm, text, "getRotationOfChar", 1, |cx, t, a| Ok(JsValue::number(glyph_at(cx, t, a)?.angle.to_degrees())));
    method(vm, text, "getCharNumAtPosition", 0, |cx, t, a| {
        let p = members(cx, arg(a, 0), ["x", "y"])?.map(f64::from);
        let mut index = 0;
        let mut found = None;
        for g in glyphs(cx, t)? {
            // The character painted last is on top.
            if g.contains(p) { found = Some(index); }
            index += g.units;
        }
        Ok(JsValue::number(found.map_or(-1.0, |i| i as f64)))
    });

    let root = h.bootstrap_root_proto("SVGSVGElement");
    method(vm, root, "createSVGRect", 0, |cx, _, _| dom_rect(cx, Rect::ZERO));
    method(vm, root, "createSVGPoint", 0, |cx, _, _| to_point(cx, 0.0, 0.0));
    method(vm, root, "createSVGMatrix", 0, |cx, _, _| to_matrix(cx, IDENTITY));
    method(vm, root, "getIntersectionList", 2, |cx, t, a| listed(cx, t, a, false));
    method(vm, root, "getEnclosureList", 2, |cx, t, a| listed(cx, t, a, true));
    method(vm, root, "checkIntersection", 2, |cx, t, a| checked(cx, t, a, false));
    method(vm, root, "checkEnclosure", 2, |cx, t, a| checked(cx, t, a, true));
}
