/// Main SVG parser: takes an SVG string, parses it with the HTML parser,
/// and walks the HtmlDoc to build an SvgDocument.
use makepad_html::{parse_html, HtmlWalker};
use makepad_live_id::*;

use crate::animate::{parse_animate_element, parse_animate_transform_element};
use crate::color::parse_color;
use crate::document::*;
use crate::gradient::{parse_linear_gradient, parse_radial_gradient, parse_stop};
use crate::path::VectorPath;
use crate::path_data::parse_path_data;
use crate::style::parse_style_from_element;
use crate::transform::parse_transform;
use crate::units::{parse_length, parse_number, parse_points, parse_viewbox};

/// Groups nest at most this deep in the tree; deeper groups fold into the group at this depth.
pub const MAX_GROUP_DEPTH: usize = 128;

/// What the parse folded away, for the caller's one log line. `None` on the document when
/// nothing was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SvgCollapse {
    /// The deepest group nesting the input had.
    pub deepest: usize,
    /// How many groups were folded into the level-`MAX_GROUP_DEPTH` group.
    pub groups: usize,
    /// How many `animate` / `animateTransform` elements on folded groups were dropped.
    pub animations_dropped: usize,
}

pub fn parse_svg(svg_str: &str) -> SvgDocument {
    let mut errors = None;
    let doc = parse_html(svg_str, &mut errors, InternLiveId::No);
    let mut walker = doc.new_walker();
    let mut svg_doc = SvgDocument::default();
    let mut notes = SvgCollapse::default();

    // Find the <svg> root element
    while !walker.done() {
        if let Some(tag) = walker.open_tag_lc() {
            if tag == live_id!(svg) {
                parse_svg_root(&mut walker, &mut svg_doc, &mut notes);
                break;
            }
        }
        walker.walk();
    }

    if notes.groups > 0 {
        svg_doc.collapse = Some(notes);
    }
    svg_doc.resolve_gradient_hrefs();
    svg_doc
}

fn parse_svg_root(walker: &mut HtmlWalker, doc: &mut SvgDocument, notes: &mut SvgCollapse) {
    // Extract viewBox, width, height
    if let Some(vb) = walker.find_attr_lc(live_id!(viewbox)) {
        doc.viewbox = parse_viewbox(vb);
    }
    if let Some(w) = walker.find_attr_lc(live_id!(width)) {
        doc.width = parse_length(w);
    }
    if let Some(h) = walker.find_attr_lc(live_id!(height)) {
        doc.height = parse_length(h);
    }

    // Parse style/presentation attributes from the root <svg> element
    // so that attributes like `fill="none"` are properly inherited by children.
    let default_style = parse_style_from_element(walker, &SvgStyle::default());
    walker.walk();

    while !walker.done() {
        if walker.close_tag_lc() == Some(live_id!(svg)) {
            break;
        }
        if let Some(tag) = walker.open_tag_lc() {
            match tag {
                t if t == live_id!(defs) => {
                    parse_defs(walker, &mut doc.defs, notes);
                }
                _ => {
                    if let Some(node) = parse_node(walker, &default_style, 0, notes) {
                        doc.root.push(node);
                        continue; // parse_node already advanced walker
                    }
                }
            }
        }
        walker.walk();
    }
}

fn parse_defs(walker: &mut HtmlWalker, defs: &mut SvgDefs, notes: &mut SvgCollapse) {
    walker.walk();
    while !walker.done() {
        if walker.close_tag_lc() == Some(live_id!(defs)) {
            break;
        }
        if let Some(tag) = walker.open_tag_lc() {
            match tag {
                t if t == live_id!(lineargradient) => {
                    let (id, mut grad) = parse_linear_gradient(walker);
                    parse_gradient_stops(walker, &mut grad, live_id!(lineargradient));
                    if let Some(id) = id {
                        defs.gradients.insert(id, grad);
                    }
                    continue;
                }
                t if t == live_id!(radialgradient) => {
                    let (id, mut grad) = parse_radial_gradient(walker);
                    parse_gradient_stops(walker, &mut grad, live_id!(radialgradient));
                    if let Some(id) = id {
                        defs.gradients.insert(id, grad);
                    }
                    continue;
                }
                t if t == live_id!(symbol) => {
                    parse_symbol(walker, defs, notes);
                    continue;
                }
                t if t == live_id!(filter) => {
                    if let Some(filter) = parse_filter(walker) {
                        defs.filters.insert(filter.id.clone(), filter);
                    }
                    continue;
                }
                _ => {
                    walker.jump_to_close();
                }
            }
        }
        walker.walk();
    }
}

fn parse_filter(walker: &mut HtmlWalker) -> Option<SvgFilter> {
    let id = walker.find_attr_lc(live_id!(id))?.to_string();
    let mut effects = Vec::new();

    // State for assembling feGaussianBlur + feOffset + feFlood into a DropShadow
    let mut blur_std_dev: Option<f32> = None;
    let mut offset_dx: Option<f32> = None;
    let mut offset_dy: Option<f32> = None;
    let mut flood_color: Option<(f32, f32, f32, f32)> = None;

    walker.walk();
    while !walker.done() {
        if walker.close_tag_lc() == Some(live_id!(filter)) {
            break;
        }
        if let Some(tag) = walker.open_tag_lc() {
            match tag {
                t if t == live_id!(fedropshadow) => {
                    let dx = walker
                        .find_attr_lc(live_id!(dx))
                        .and_then(parse_number)
                        .unwrap_or(2.0);
                    let dy = walker
                        .find_attr_lc(live_id!(dy))
                        .and_then(parse_number)
                        .unwrap_or(2.0);
                    let std_dev = walker
                        .find_attr_lc(live_id!(stddeviation))
                        .and_then(parse_number)
                        .unwrap_or(2.0);
                    let color = walker
                        .find_attr_lc(live_id!(flood - color))
                        .and_then(|s| parse_color(s))
                        .unwrap_or((0.0, 0.0, 0.0, 1.0));
                    let opacity = walker
                        .find_attr_lc(live_id!(flood - opacity))
                        .and_then(parse_number)
                        .unwrap_or(1.0);
                    effects.push(SvgFilterEffect::DropShadow {
                        dx,
                        dy,
                        std_dev,
                        color: (color.0, color.1, color.2, color.3 * opacity),
                    });
                    walker.jump_to_close();
                }
                t if t == live_id!(fegaussianblur) => {
                    blur_std_dev = walker
                        .find_attr_lc(live_id!(stddeviation))
                        .and_then(parse_number);
                    walker.jump_to_close();
                }
                t if t == live_id!(feoffset) => {
                    offset_dx = walker.find_attr_lc(live_id!(dx)).and_then(parse_number);
                    offset_dy = walker.find_attr_lc(live_id!(dy)).and_then(parse_number);
                    walker.jump_to_close();
                }
                t if t == live_id!(feflood) => {
                    flood_color = walker
                        .find_attr_lc(live_id!(flood - color))
                        .and_then(|s| parse_color(s));
                    if let Some(opacity) = walker
                        .find_attr_lc(live_id!(flood - opacity))
                        .and_then(parse_number)
                    {
                        if let Some(ref mut c) = flood_color {
                            c.3 *= opacity;
                        }
                    }
                    walker.jump_to_close();
                }
                _ => {
                    walker.jump_to_close();
                }
            }
        }
        walker.walk();
    }

    // If we collected blur+offset components, assemble into a DropShadow
    if effects.is_empty() && blur_std_dev.is_some() {
        effects.push(SvgFilterEffect::DropShadow {
            dx: offset_dx.unwrap_or(0.0),
            dy: offset_dy.unwrap_or(0.0),
            std_dev: blur_std_dev.unwrap_or(2.0),
            color: flood_color.unwrap_or((0.0, 0.0, 0.0, 0.6)),
        });
    }

    if effects.is_empty() {
        return None;
    }

    Some(SvgFilter { id, effects })
}

fn parse_symbol(walker: &mut HtmlWalker, defs: &mut SvgDefs, notes: &mut SvgCollapse) {
    let id = walker.find_attr_lc(live_id!(id)).map(|s| s.to_string());
    let viewbox = walker
        .find_attr_lc(live_id!(viewbox))
        .and_then(parse_viewbox);
    let default_style = SvgStyle::default();
    let mut children = Vec::new();

    walker.walk();
    while !walker.done() {
        if walker.close_tag_lc() == Some(live_id!(symbol)) {
            walker.walk();
            if let Some(id) = id {
                defs.symbols.insert(
                    id.clone(),
                    SvgSymbol {
                        id,
                        viewbox,
                        children,
                    },
                );
            }
            return;
        }
        if walker.open_tag_lc().is_some() {
            if let Some(node) = parse_node(walker, &default_style, 0, notes) {
                children.push(node);
                continue;
            }
        }
        walker.walk();
    }
    if let Some(id) = id {
        defs.symbols.insert(
            id.clone(),
            SvgSymbol {
                id,
                viewbox,
                children,
            },
        );
    }
}

fn parse_gradient_stops(walker: &mut HtmlWalker, grad: &mut SvgGradient, close_tag: LiveId) {
    walker.walk();
    while !walker.done() {
        if walker.close_tag_lc() == Some(close_tag) {
            break;
        }
        if let Some(tag) = walker.open_tag_lc() {
            if tag == live_id!(stop) {
                grad.stops.push(parse_stop(walker));
                // Skip to close of <stop> (usually self-closing)
                walker.walk(); // move past the stop element
                continue;
            }
        }
        walker.walk();
    }
}

/// `depth` is the number of groups open around this node.
fn parse_node(
    walker: &mut HtmlWalker,
    parent_style: &SvgStyle,
    depth: usize,
    notes: &mut SvgCollapse,
) -> Option<SvgNode> {
    let tag = walker.open_tag_lc()?;
    if tag == live_id!(g) {
        return Some(parse_group(walker, parent_style, depth + 1, notes));
    }
    parse_leaf(walker, tag, parent_style)
}

/// The elements that never contain other nodes, so never recurse.
fn parse_leaf(walker: &mut HtmlWalker, tag: LiveId, parent_style: &SvgStyle) -> Option<SvgNode> {
    match tag {
        t if t == live_id!(path) => Some(parse_path(walker, parent_style)),
        t if t == live_id!(rect) => Some(parse_rect(walker, parent_style)),
        t if t == live_id!(circle) => Some(parse_circle(walker, parent_style)),
        t if t == live_id!(ellipse) => Some(parse_ellipse(walker, parent_style)),
        t if t == live_id!(line) => Some(parse_line(walker, parent_style)),
        t if t == live_id!(polyline) => Some(parse_polyline(walker, parent_style)),
        t if t == live_id!(polygon) => Some(parse_polygon(walker, parent_style)),
        t if t == live_id!(use) => Some(parse_use(walker, parent_style)),
        _ => {
            walker.jump_to_close();
            walker.walk();
            None
        }
    }
}

fn parse_common_attrs(walker: &HtmlWalker) -> (Option<String>, Transform2d) {
    let id = walker.find_attr_lc(live_id!(id)).map(|s| s.to_string());
    let transform = walker
        .find_attr_lc(live_id!(transform))
        .map(|s| parse_transform(s))
        .unwrap_or_default();
    (id, transform)
}

fn parse_child_animations(
    walker: &mut HtmlWalker,
    close_tag: LiveId,
    animations: &mut Vec<SvgAnimate>,
    animate_transforms: &mut Vec<SvgAnimateTransform>,
) {
    walker.walk();
    while !walker.done() {
        if walker.close_tag_lc() == Some(close_tag) {
            break;
        }
        if let Some(tag) = walker.open_tag_lc() {
            if tag == live_id!(animate) {
                animations.push(parse_animate_element(walker));
                walker.walk();
                continue;
            }
            if tag == live_id!(animatetransform) {
                animate_transforms.push(parse_animate_transform_element(walker));
                walker.walk();
                continue;
            }
            // Skip unknown child elements
            walker.jump_to_close();
        }
        walker.walk();
    }
}

fn parse_group(
    walker: &mut HtmlWalker,
    parent_style: &SvgStyle,
    depth: usize,
    notes: &mut SvgCollapse,
) -> SvgNode {
    notes.deepest = notes.deepest.max(depth);
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let mut group = SvgGroup {
        id,
        style: style.clone(),
        transform,
        children: Vec::new(),
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    walker.walk();
    while !walker.done() {
        if walker.close_tag_lc() == Some(live_id!(g)) {
            walker.walk();
            return SvgNode::Group(group);
        }
        if let Some(tag) = walker.open_tag_lc() {
            if tag == live_id!(animate) {
                group.animations.push(parse_animate_element(walker));
                walker.walk();
                continue;
            }
            if tag == live_id!(animatetransform) {
                group
                    .animate_transforms
                    .push(parse_animate_transform_element(walker));
                walker.walk();
                continue;
            }
            if depth == MAX_GROUP_DEPTH && tag == live_id!(g) {
                parse_collapsed(walker, &group.style, &mut group.children, depth + 1, notes);
                continue;
            }
            if let Some(node) = parse_node(walker, &group.style, depth, notes) {
                group.children.push(node);
                continue;
            }
        }
        walker.walk();
    }
    SvgNode::Group(group)
}

/// At an open `<g>` past the bound: reads through its matching close, pushing every leaf below it
/// into `into`, each with the folded groups' transforms composed into its own and the style the
/// nested tree would have given it. A loop with its own stack; it never recurses. `depth` is the
/// nesting depth of the first folded group.
fn parse_collapsed(
    walker: &mut HtmlWalker,
    parent_style: &SvgStyle,
    into: &mut Vec<SvgNode>,
    depth: usize,
    notes: &mut SvgCollapse,
) {
    // One entry per open folded group: its computed style and its transform composed with the
    // folded groups around it.
    let mut open: Vec<(SvgStyle, Transform2d)> = Vec::new();
    while !walker.done() {
        if walker.close_tag_lc() == Some(live_id!(g)) {
            open.pop();
            walker.walk();
            if open.is_empty() {
                return;
            }
            continue;
        }
        if let Some(tag) = walker.open_tag_lc() {
            if tag == live_id!(g) {
                let style = parse_style_from_element(
                    walker,
                    open.last().map_or(parent_style, |(style, _)| style),
                );
                let (_, own) = parse_common_attrs(walker);
                let xf = match open.last() {
                    Some((_, outer)) => own.then(outer),
                    None => own,
                };
                open.push((style, xf));
                notes.groups += 1;
                notes.deepest = notes.deepest.max(depth + open.len() - 1);
                walker.walk();
                continue;
            }
            if tag == live_id!(animate) || tag == live_id!(animatetransform) {
                notes.animations_dropped += 1;
                walker.jump_to_close();
                walker.walk();
                continue;
            }
            let (style, xf) = open.last().unwrap();
            if let Some(mut node) = parse_leaf(walker, tag, style) {
                let own = node.transform_mut();
                *own = own.then(xf);
                into.push(node);
            }
            continue;
        }
        walker.walk();
    }
}

fn parse_path(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let mut path = VectorPath::new();
    if let Some(d) = walker.find_attr_lc(live_id!(d)) {
        parse_path_data(d, &mut path);
    }

    let mut svg_path = SvgPath {
        id,
        style,
        transform,
        path,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    // Check for child animations
    parse_child_animations(
        walker,
        live_id!(path),
        &mut svg_path.animations,
        &mut svg_path.animate_transforms,
    );
    walker.walk();
    SvgNode::Path(svg_path)
}

fn parse_rect(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let x = walker
        .find_attr_lc(live_id!(x))
        .and_then(parse_length)
        .unwrap_or(0.0);
    let y = walker
        .find_attr_lc(live_id!(y))
        .and_then(parse_length)
        .unwrap_or(0.0);
    let width = walker
        .find_attr_lc(live_id!(width))
        .and_then(parse_length)
        .unwrap_or(0.0);
    let height = walker
        .find_attr_lc(live_id!(height))
        .and_then(parse_length)
        .unwrap_or(0.0);
    let rx = walker
        .find_attr_lc(live_id!(rx))
        .and_then(parse_length)
        .unwrap_or(0.0);
    let ry = walker
        .find_attr_lc(live_id!(ry))
        .and_then(parse_length)
        .unwrap_or(rx);

    let mut rect = SvgRect {
        id,
        style,
        transform,
        x,
        y,
        width,
        height,
        rx,
        ry,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(rect),
        &mut rect.animations,
        &mut rect.animate_transforms,
    );
    walker.walk();
    SvgNode::Rect(rect)
}

fn parse_circle(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let cx = walker
        .find_attr_lc(live_id!(cx))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let cy = walker
        .find_attr_lc(live_id!(cy))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let r = walker
        .find_attr_lc(live_id!(r))
        .and_then(parse_number)
        .unwrap_or(0.0);

    let mut circ = SvgCircle {
        id,
        style,
        transform,
        cx,
        cy,
        r,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(circle),
        &mut circ.animations,
        &mut circ.animate_transforms,
    );
    walker.walk();
    SvgNode::Circle(circ)
}

fn parse_ellipse(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let cx = walker
        .find_attr_lc(live_id!(cx))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let cy = walker
        .find_attr_lc(live_id!(cy))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let rx = walker
        .find_attr_lc(live_id!(rx))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let ry = walker
        .find_attr_lc(live_id!(ry))
        .and_then(parse_number)
        .unwrap_or(0.0);

    let mut ell = SvgEllipse {
        id,
        style,
        transform,
        cx,
        cy,
        rx,
        ry,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(ellipse),
        &mut ell.animations,
        &mut ell.animate_transforms,
    );
    walker.walk();
    SvgNode::Ellipse(ell)
}

fn parse_line(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let x1 = walker
        .find_attr_lc(live_id!(x1))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let y1 = walker
        .find_attr_lc(live_id!(y1))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let x2 = walker
        .find_attr_lc(live_id!(x2))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let y2 = walker
        .find_attr_lc(live_id!(y2))
        .and_then(parse_number)
        .unwrap_or(0.0);

    let mut line = SvgLine {
        id,
        style,
        transform,
        x1,
        y1,
        x2,
        y2,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(line),
        &mut line.animations,
        &mut line.animate_transforms,
    );
    walker.walk();
    SvgNode::Line(line)
}

fn parse_polyline(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let points = walker
        .find_attr_lc(live_id!(points))
        .map(|s| parse_points(s))
        .unwrap_or_default();

    let mut poly = SvgPolyline {
        id,
        style,
        transform,
        points,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(polyline),
        &mut poly.animations,
        &mut poly.animate_transforms,
    );
    walker.walk();
    SvgNode::Polyline(poly)
}

fn parse_polygon(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let points = walker
        .find_attr_lc(live_id!(points))
        .map(|s| parse_points(s))
        .unwrap_or_default();

    let mut poly = SvgPolygon {
        id,
        style,
        transform,
        points,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(polygon),
        &mut poly.animations,
        &mut poly.animate_transforms,
    );
    walker.walk();
    SvgNode::Polygon(poly)
}

fn parse_use(walker: &mut HtmlWalker, parent_style: &SvgStyle) -> SvgNode {
    let style = parse_style_from_element(walker, parent_style);
    let (id, transform) = parse_common_attrs(walker);
    let x = walker
        .find_attr_lc(live_id!(x))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let y = walker
        .find_attr_lc(live_id!(y))
        .and_then(parse_number)
        .unwrap_or(0.0);
    let width = walker.find_attr_lc(live_id!(width)).and_then(parse_length);
    let height = walker.find_attr_lc(live_id!(height)).and_then(parse_length);

    // SVG <use> href can be href="..." or xlink:href="..."
    let href = walker
        .find_attr_lc(live_id!(href))
        .or_else(|| walker.find_attr_lc(live_id!(xlink:href)))
        .unwrap_or("")
        .trim_start_matches('#')
        .to_string();

    let mut svg_use = SvgUse {
        id,
        href,
        x,
        y,
        width,
        height,
        style,
        transform,
        animations: Vec::new(),
        animate_transforms: Vec::new(),
    };

    parse_child_animations(
        walker,
        live_id!(use),
        &mut svg_use.animations,
        &mut svg_use.animate_transforms,
    );
    walker.walk();
    SvgNode::Use(svg_use)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECT: &str = r#"<rect x="0" y="0" width="1" height="1"/>"#;

    fn nested(depth: usize, open: &str, leaf: &str) -> String {
        format!("<svg>{}{}{}</svg>", open.repeat(depth), leaf, "</g>".repeat(depth))
    }

    /// The deepest group nesting on any path from the root, walked with an explicit stack.
    fn group_depth(doc: &SvgDocument) -> usize {
        let mut deepest = 0;
        let mut stack: Vec<(&SvgNode, usize)> = doc.root.iter().map(|n| (n, 0)).collect();
        while let Some((node, depth)) = stack.pop() {
            if let SvgNode::Group(g) = node {
                deepest = deepest.max(depth + 1);
                stack.extend(g.children.iter().map(|n| (n, depth + 1)));
            }
        }
        deepest
    }

    /// Every rect with its fill and its origin, composing transforms as `render_group` does
    /// (the child's own transform first, then the group's), in document order.
    fn rects(doc: &SvgDocument) -> Vec<(Option<SvgPaint>, (f32, f32))> {
        let mut out = Vec::new();
        let mut stack: Vec<(&SvgNode, Transform2d)> =
            doc.root.iter().rev().map(|n| (n, Transform2d::identity())).collect();
        while let Some((node, parent)) = stack.pop() {
            match node {
                SvgNode::Group(g) => {
                    let xf = g.transform.then(&parent);
                    stack.extend(g.children.iter().rev().map(|n| (n, xf.clone())));
                }
                SvgNode::Rect(r) => {
                    let xf = r.transform.then(&parent);
                    out.push((r.style.fill.clone(), (xf.a * r.x + xf.c * r.y + xf.e, xf.b * r.x + xf.d * r.y + xf.f)));
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn deep_groups_fold_into_the_bound() {
        let open = r#"<g transform="translate(1,0)">"#;
        let doc = parse_svg(&nested(200, open, RECT));
        assert_eq!(group_depth(&doc), 128, "200 nested groups fold to the bound");
        let found = rects(&doc);
        assert_eq!(found.len(), 1, "no leaf is lost");
        assert_eq!(found[0].1, (200.0, 0.0), "folded transforms compose into the leaf");
        assert_eq!(
            doc.collapse,
            Some(SvgCollapse { deepest: 200, groups: 72, animations_dropped: 0 }),
            "the fold is counted"
        );

        let doc = parse_svg(&nested(128, open, RECT));
        assert_eq!(group_depth(&doc), 128);
        assert_eq!(rects(&doc)[0].1, (128.0, 0.0), "128 levels are not folded");
        assert_eq!(doc.collapse, None, "nothing folded at the bound");

        // A folded group's style reaches its leaves; leaves keep document order.
        let svg = format!(
            "<svg>{}<g fill=\"red\"><rect x=\"1\" width=\"1\" height=\"1\"/></g><g transform=\"translate(0,5)\"><rect x=\"2\" width=\"1\" height=\"1\"/></g>{}</svg>",
            "<g>".repeat(128),
            "</g>".repeat(128)
        );
        let doc = parse_svg(&svg);
        let found = rects(&doc);
        assert_eq!(group_depth(&doc), 128);
        assert!(matches!(found[0].0, Some(SvgPaint::Color(r, _, _, _)) if r == 1.0), "folded fill is inherited: {:?}", found[0].0);
        assert_eq!((found[0].1, found[1].1), ((1.0, 0.0), (2.0, 5.0)), "document order and transforms");

        // An animation on a folded group is dropped and counted; the leaf stays put.
        let svg = format!(
            "<svg>{}<g transform=\"translate(3,0)\"><animateTransform attributeName=\"transform\" type=\"rotate\" from=\"0\" to=\"90\" dur=\"1s\"/>{}</g>{}</svg>",
            "<g>".repeat(128),
            RECT,
            "</g>".repeat(128)
        );
        let doc = parse_svg(&svg);
        assert_eq!(doc.collapse.as_ref().map(|c| c.animations_dropped), Some(1));
        assert_eq!(rects(&doc)[0].1, (3.0, 0.0), "the leaf is at the static position");
        assert!(!doc.has_animations(), "the dropped animation is gone");

        // The stack: a 4000-level input parses, is walked by the readers and dropped on 1 MiB.
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let doc = parse_svg(&nested(4000, "<g>", RECT));
                assert_eq!(group_depth(&doc), 128);
                let _ = doc.compute_bounds();
                let _ = doc.has_animations();
            })
            .unwrap()
            .join()
            .expect("4000 nested groups parse, read and drop on a 1 MiB stack");
    }
}
