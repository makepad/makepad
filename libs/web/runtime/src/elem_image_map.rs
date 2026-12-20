#![forbid(unsafe_code)]
//! HTML image maps: the `<area>` of an `<img usemap>` under a point.
use crate::js_host::WebHost;
use crate::tree_build::layout_id;
use makepad_web_dom::{Namespace, NodeId};
use makepad_web_layout::PaintableTree;
use makepad_web_types::Point;

/// The `<map>` a `usemap` value names: the first in the image's tree with that `id` or `name`.
fn map_of(h: &WebHost, img: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let (_, name) = dom.get_attr(img, "usemap")?.split_once('#')?;
    if name.is_empty() { return None; }
    dom.descendants(dom.subtree_root(img)).find(|&n| {
        dom.is_element(n, Namespace::Html, "map")
            && (dom.get_attr(n, "id") == Some(name) || dom.get_attr(n, "name") == Some(name))
    })
}

/// The image in the tree of the `<area>` `area` that uses the map holding it.
pub(crate) fn image_of(h: &WebHost, area: NodeId) -> Option<NodeId> {
    let dom = &h.page.dom;
    let map = dom.ancestors(area).find(|&n| dom.is_element(n, Namespace::Html, "map"))?;
    dom.descendants(dom.subtree_root(area))
        .find(|&n| dom.is_element(n, Namespace::Html, "img") && dom.has_attr(n, "usemap") && map_of(h, n) == Some(map))
}

/// HTML "rules for parsing a list of floating-point numbers".
fn coords(value: &str) -> Vec<f32> {
    value.split([' ', '\t', '\n', '\r', '\x0c', ',', ';']).filter_map(|item| {
        let item = item.trim_start_matches(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'));
        if item.is_empty() { return None; }
        // The longest numeric prefix; a value with none is zero.
        let mut end = item.len();
        while end > 0 && !(item.is_char_boundary(end) && item[..end].parse::<f32>().is_ok()) { end -= 1; }
        Some(item[..end].parse::<f32>().ok().filter(|v| v.is_finite()).unwrap_or(0.0))
    }).collect()
}

/// Whether the shape of `area` covers `p`, in CSS px from the image's content box.
fn covers(h: &WebHost, area: NodeId, p: Point) -> bool {
    let dom = &h.page.dom;
    let shape = dom.get_attr(area, "shape").unwrap_or("").to_ascii_lowercase();
    let c = coords(dom.get_attr(area, "coords").unwrap_or(""));
    match shape.as_str() {
        "default" => true,
        "circle" | "circ" => c.len() >= 3 && c[2] > 0.0 && (p.x - c[0]).hypot(p.y - c[1]) < c[2],
        "poly" | "polygon" => {
            if c.len() < 6 { return false; }
            let points: Vec<_> = c.chunks_exact(2).collect();
            let mut inside = false;
            let mut last = points[points.len() - 1];
            for &point in &points {
                // A point on an edge is in the shape.
                if (point[0] - last[0]) * (p.y - last[1]) == (point[1] - last[1]) * (p.x - last[0])
                    && p.x >= point[0].min(last[0]) && p.x <= point[0].max(last[0])
                    && p.y >= point[1].min(last[1]) && p.y <= point[1].max(last[1])
                {
                    return true;
                }
                if (point[1] > p.y) != (last[1] > p.y)
                    && p.x < (last[0] - point[0]) * (p.y - point[1]) / (last[1] - point[1]) + point[0]
                {
                    inside = !inside;
                }
                last = point;
            }
            inside
        }
        _ => c.len() >= 4
            && p.x >= c[0].min(c[2]) && p.x < c[0].max(c[2])
            && p.y >= c[1].min(c[3]) && p.y < c[1].max(c[3]),
    }
}

/// What a hit on `n` at `pt` (in `tree`'s viewport) really hits: the first `<area>` of the
/// image's map covering the point, or `n` itself. Costs a tree walk per hit on a mapped image.
pub(crate) fn retarget(h: &WebHost, tree: &PaintableTree, n: NodeId, pt: Point) -> NodeId {
    if !h.page.dom.is_element(n, Namespace::Html, "img") || h.page.dom.get_attr(n, "usemap").is_none() { return n; }
    let Some(map) = map_of(h, n) else { return n };
    let (Some(rect), Some(node)) = (tree.bounding_client_rect(layout_id(n)), tree.find(layout_id(n))) else { return n };
    let local = Point::new(
        pt.x - rect.x - (node.content_box.x - node.border_box.x),
        pt.y - rect.y - (node.content_box.y - node.border_box.y),
    );
    h.page.dom.descendants(map)
        .find(|&a| h.page.dom.is_element(a, Namespace::Html, "area") && covers(h, a, local))
        .unwrap_or(n)
}
