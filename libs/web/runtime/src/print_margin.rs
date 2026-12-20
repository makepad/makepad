#![forbid(unsafe_code)]
//! The page-margin boxes (CSS Paged Media 3 §5): the generated content around the page area, the
//! size each box takes of its edge, and the counters that run from page to page (§6).

use super::cascade::MARGIN_BOXES;
use super::page::{resolve_edges, Frame};
use super::{important, sheet, Boxes};
use crate::tree_build::build_images::{content_image, css_image, CssImage};
use crate::tree_build::Pictures;
use makepad_web_css::{BoxSizing, ComputedStyle, Content, ContentItem, CounterState, Declaration, LengthOrAuto, PropId, VerticalAlign};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId};
use makepad_web_types::{EdgeSizes, Rect, Size, TextMeasurer};
use std::collections::HashMap;

type Values = HashMap<String, i32>;

/// The counters of the page contexts, which follow each other as siblings do.
pub(super) struct Counters { running: Values, pages: i32 }

fn step(values: &mut Values, name: &str, by: i32) {
    let value = values.entry(name.to_owned()).or_default();
    *value = value.saturating_add(by);
}

impl Counters {
    /// They start in the scope of the root element's own counters.
    pub(super) fn new(root: Option<&ComputedStyle>, pages: usize) -> Self {
        let mut running = Values::new();
        if let Some(root) = root {
            let misc = &root.box_style.misc;
            running.extend(misc.counter_reset.iter().cloned());
            for (name, by) in &misc.counter_increment { step(&mut running, name, *by); }
            running.extend(misc.counter_set.iter().cloned());
        }
        Self { running, pages: pages as i32 }
    }

    /// What the counters are on the next page. A counter the page resets is its own; one it
    /// only increments goes on from there.
    pub(super) fn next_page(&mut self, page: &ComputedStyle) -> Values {
        let misc = &page.box_style.misc;
        let own: Values = misc.counter_reset.iter().cloned().collect();
        let mut seen = self.running.clone();
        seen.extend(own.iter().map(|(name, value)| (name.clone(), *value)));
        let counted = misc.counter_increment.iter().any(|(name, _)| name == "page");
        for (name, by) in misc.counter_increment.iter().map(|(n, by)| (n.as_str(), *by)).chain((!counted).then_some(("page", 1))) {
            step(&mut seen, name, by);
            if !own.contains_key(name) { step(&mut self.running, name, by); }
        }
        for (name, value) in &misc.counter_set {
            seen.insert(name.clone(), *value);
            if !own.contains_key(name) { self.running.insert(name.clone(), *value); }
        }
        seen.insert("pages".to_owned(), self.pages);
        seen
    }
}

/// The text `items` generate in a margin box with `style`, where the counters are `values`.
fn text(items: &[ContentItem], style: &ComputedStyle, values: &Values) -> String {
    let misc = &style.box_style.misc;
    let mut values = values.clone();
    let pages = values.get("pages").copied();
    values.extend(misc.counter_reset.iter().cloned());
    for (name, by) in &misc.counter_increment { step(&mut values, name, *by); }
    values.extend(misc.counter_set.iter().cloned());
    // The number of pages is what it is.
    values.extend(pages.map(|n| ("pages".to_owned(), n)));
    let mut counted = ComputedStyle::default();
    counted.box_style.display = makepad_web_css::Display::Block;
    counted.box_style.misc_mut().counter_set = values.into_iter().collect();
    let mut state = CounterState::default();
    state.enter(0, &counted, false);
    state.text(items)
}

/// One margin box on its way to a size.
struct MarginBox {
    /// Its place along its edge: 0 at the start, 1 in the centre, 2 at the end.
    slot: usize,
    declarations: Vec<Declaration>,
    style: ComputedStyle,
    children: Vec<LayoutInputNode>,
    padding: EdgeSizes,
    /// Outer sizes along the edge, as far as they are known.
    fixed: Option<f32>,
    least: f32,
    most: f32,
    /// The narrowest and the widest the content goes.
    content: (f32, f32),
}

impl MarginBox {
    fn z_index(&self) -> i32 { self.style.box_style.pos.z_index.unwrap_or(0) }
    fn range(&self) -> (f32, f32) { self.fixed.map_or(self.content, |v| (v, v)) }

    /// The x axis (`across`) or the y axis in an edge of the size `base`.
    fn axis(&self, across: bool, base: Size) -> Axis<'_> {
        let bs = &self.style.box_style;
        let (m, limits, p) = (&bs.margin, &bs.limits, self.padding);
        let (declared, least, most, start, end, base, edges) = if across {
            (&bs.width, &limits.min_width, &limits.max_width, &m.left, &m.right, base.width, bs.border_width.horizontal() + p.horizontal())
        } else {
            (&bs.height, &limits.min_height, &limits.max_height, &m.top, &m.bottom, base.height, bs.border_width.vertical() + p.vertical())
        };
        let content = |l: &LengthOrAuto| l.resolve(base).map(|v| if limits.box_sizing == BoxSizing::BorderBox { (v - edges).max(0.0) } else { v });
        Axis { declared, size: content(declared), least: content(least), most: content(most), start: start.resolve(base), end: end.resolve(base), edges }
    }
}

/// One edge of the page, or a corner of it.
#[derive(Clone, Copy)]
struct Edge {
    rect: Rect,
    /// Whether the boxes lie next to each other.
    across: bool,
    /// Whether the page area is further right, and further down.
    inward: (bool, bool),
}

/// What the style of a margin box says about one axis, in px; sizes are of the content.
struct Axis<'a> {
    declared: &'a LengthOrAuto,
    size: Option<f32>,
    least: Option<f32>,
    most: Option<f32>,
    start: Option<f32>,
    end: Option<f32>,
    /// Border and padding.
    edges: f32,
}

pub(super) struct MarginBoxes<'a> {
    pub frame: &'a Frame,
    pub boxes: &'a Boxes,
    pub pictures: &'a Pictures,
    pub values: &'a Values,
}

impl MarginBoxes<'_> {
    /// The margin boxes that are there, laid out, in painting order with their `z-index`.
    pub(super) fn build(&self, measurer: &mut dyn TextMeasurer) -> Vec<(i32, LayoutInputNode)> {
        let Frame { size, margin: m, .. } = *self.frame;
        let (right, bottom) = (size.width - m.right, size.height - m.bottom);
        let (width, height) = ((right - m.left).max(0.0), (bottom - m.top).max(0.0));
        let edge = |x, y, width, height, across, inward| Edge { rect: Rect::new(x, y, width, height), across, inward };
        let corners = [
            ("top-left-corner", edge(0.0, 0.0, m.left, m.top, true, (true, true))),
            ("top-right-corner", edge(right, 0.0, m.right, m.top, true, (false, true))),
            ("bottom-right-corner", edge(right, bottom, m.right, m.bottom, true, (false, false))),
            ("bottom-left-corner", edge(0.0, bottom, m.left, m.bottom, true, (true, false))),
        ];
        let edges = [
            (["top-left", "top-center", "top-right"], edge(m.left, 0.0, width, m.top, true, (false, true))),
            (["right-top", "right-middle", "right-bottom"], edge(right, m.top, m.right, height, false, (false, false))),
            (["bottom-left", "bottom-center", "bottom-right"], edge(m.left, bottom, width, m.bottom, true, (false, false))),
            (["left-top", "left-middle", "left-bottom"], edge(0.0, m.top, m.left, height, false, (true, false))),
        ];
        let mut out = Vec::new();
        for (name, edge) in corners { self.corner(name, edge, &mut out, measurer); }
        for (names, edge) in edges { self.edge(&names, edge, &mut out, measurer); }
        out.sort_by_key(|(at, z, _)| (*z, *at));
        out.into_iter().map(|(_, z, node)| (z, node)).collect()
    }

    /// The box `name`, when its content generates it.
    fn generate(&self, name: &str, slot: usize) -> Option<(usize, MarginBox)> {
        let at = MARGIN_BOXES.iter().position(|b| b.0 == name)?;
        let own = &self.frame.margin_boxes.iter().find(|b| b.0 == at)?.1;
        let (_, align, vertical) = MARGIN_BOXES[at];
        let defaults = makepad_web_css::parse_inline_style(&format!("text-align: {align}; vertical-align: {vertical}"));
        let declarations: Vec<_> = defaults.into_iter().chain(own.iter().cloned()).collect();
        let style = self.boxes.cascade(&declarations, Some(&self.frame.style));
        let child = match &style.box_style.misc.content {
            Content::Text(text) => LayoutInputNode::text(2, text),
            Content::Items(items) => LayoutInputNode::text(2, &text(items, &style, self.values)),
            Content::Normal | Content::None => {
                let source = content_image(&style.box_style)?;
                let mut node = LayoutInputNode::element(2, "img", self.boxes.style("display: inline", Some(&style)), Vec::new());
                if let LayoutInputNode::Element { replaced, .. } = &mut node {
                    (replaced.intrinsic_size, replaced.content) = match css_image(self.pictures, &source, &style)? {
                        CssImage::Raster(handle, size) => (Some(size), Some(makepad_web_layout::PaintContent::Image(handle))),
                        CssImage::Svg(handle, size) => (Some(size), Some(makepad_web_layout::PaintContent::Svg(handle))),
                        CssImage::Pending => (Some(Size::ZERO), None),
                    };
                }
                node
            }
        };
        Some((at, MarginBox {
            slot, declarations, style, children: vec![child], padding: EdgeSizes::ZERO, fixed: None, least: 0.0, most: f32::INFINITY, content: (0.0, 0.0),
        }))
    }

    fn part(&self, b: &MarginBox, css: &str) -> LayoutInputNode {
        let declarations: Vec<_> = b.declarations.iter().cloned().chain(important(css)).collect();
        let style = self.pictures.used_style(&self.boxes.cascade(&declarations, Some(&self.frame.style)));
        LayoutInputNode::element(1, "div", style, b.children.clone())
    }

    /// Sizes and places the box of a corner: each axis is like the one across an edge (§5.3.1).
    fn corner(&self, name: &str, edge: Edge, out: &mut Vec<(usize, i32, LayoutInputNode)>, measurer: &mut dyn TextMeasurer) {
        let Some((at, mut b)) = self.generate(name, 0) else { return };
        let base = Size::new(edge.rect.width, edge.rect.height);
        b.padding = resolve_edges(&b.style.box_style.padding, base);
        // Along the lines first: how long the lines are says how many there are.
        let across = !b.style.inherited.writing_mode().is_vertical();
        let along = self.solve(&b, across, true, None, edge, measurer);
        let down = self.solve(&b, !across, false, Some(along.1), edge, measurer);
        let (x, y) = if across { (along, down) } else { (down, along) };
        out.push((at, b.z_index(), self.placed(&b, edge, x, y)));
    }

    /// Sizes and places the boxes `names` of one edge (§5.3).
    fn edge(&self, names: &[&str], edge: Edge, out: &mut Vec<(usize, i32, LayoutInputNode)>, measurer: &mut dyn TextMeasurer) {
        let mut here: Vec<_> = names.iter().enumerate().filter_map(|(slot, name)| self.generate(name, slot)).collect();
        if here.is_empty() { return; }
        let across = edge.across;
        let base = Size::new(edge.rect.width, edge.rect.height);
        let length = if across { base.width } else { base.height };
        let mut sides = Vec::new();
        for (_, b) in &mut here {
            b.padding = resolve_edges(&b.style.box_style.padding, base);
            // Whether the lines run along the edge. If not, how long they are comes first.
            let lines = b.style.inherited.writing_mode().is_vertical() != across;
            let other = (!lines).then(|| self.solve(b, !across, true, None, edge, measurer));
            let main = b.axis(across, base);
            let (start, end) = (main.start.unwrap_or(0.0), main.end.unwrap_or(0.0));
            let edges = start + end + main.edges;
            let outer = |v: f32| v + edges;
            let size = main.size.or_else(|| self.size_by_content(b, across, lines, other.map(|o| o.1), length - edges, measurer));
            let (fixed, least, most) = (size.map(outer), main.least.map_or(0.0, outer), main.most.map_or(f32::INFINITY, outer));
            let content = match (fixed, lines) {
                (Some(_), _) => (0.0, 0.0),
                (None, true) => (outer(self.content_size(b, across, "min-content", None, measurer)), outer(self.content_size(b, across, "max-content", None, measurer))),
                (None, false) => { let v = outer(self.content_size(b, across, "auto", other.map(|o| o.1), measurer)); (v, v) }
            };
            (b.fixed, b.least, b.most, b.content) = (fixed, least, most, content);
            sides.push((start, edges, other));
        }
        let sizes = distribute(&mut here.iter_mut().map(|(_, b)| b).collect::<Vec<_>>(), length);
        for (((at, b), (start, edges, other)), size) in here.iter().zip(sides).zip(sizes) {
            let from = match b.slot {
                0 => 0.0,
                1 => (length - size) / 2.0,
                _ => length - size,
            } + start;
            let main = (from, (size - edges).max(0.0));
            let other = other.unwrap_or_else(|| self.solve(b, !across, false, Some(main.1), edge, measurer));
            let (x, y) = if across { (main, other) } else { (other, main) };
            out.push((*at, b.z_index(), self.placed(b, edge, x, y)));
        }
    }

    /// The start of the border box and the size of the content of `b` in one axis (the x axis
    /// `across`) where it is alone between two edges (§5.3.3). `lines` run along that axis;
    /// `other` is the size in the other one, if known.
    fn solve(&self, b: &MarginBox, across: bool, lines: bool, other: Option<f32>, edge: Edge, measurer: &mut dyn TextMeasurer) -> (f32, f32) {
        let base = Size::new(edge.rect.width, edge.rect.height);
        let (length, inward) = if across { (base.width, edge.inward.0) } else { (base.height, edge.inward.1) };
        let axis = b.axis(across, base);
        let filled = (length - axis.start.unwrap_or(0.0) - axis.end.unwrap_or(0.0) - axis.edges).max(0.0);
        let size = axis.size.or_else(|| self.size_by_content(b, across, lines, other, filled, measurer));
        let used = size.unwrap_or(filled).min(axis.most.unwrap_or(f32::INFINITY)).max(axis.least.unwrap_or(0.0));
        // An auto size fills the edge.
        if size.is_none() && used == filled { return (axis.start.unwrap_or(0.0), used); }
        let spare = length - used - axis.edges;
        let from = match (axis.start, axis.end) {
            (None, None) => spare / 2.0,
            (Some(start), None) if start <= spare => start,
            (None, Some(end)) if end <= spare => spare - end,
            // Nothing gives way: the box keeps its distance from the page area.
            (_, end) if inward => spare - end.unwrap_or(0.0),
            (start, _) => start.unwrap_or(0.0),
        };
        (from, used)
    }

    /// The size a keyword (`min-content` and so on) gives `b` in one axis, `None` for `auto`.
    fn size_by_content(&self, b: &MarginBox, across: bool, lines: bool, other: Option<f32>, room: f32, measurer: &mut dyn TextMeasurer) -> Option<f32> {
        let declared = b.axis(across, Size::ZERO).declared;
        if !matches!(declared, LengthOrAuto::MinContent | LengthOrAuto::MaxContent | LengthOrAuto::FitContent(_)) { return None; }
        if !lines { return Some(self.content_size(b, across, "auto", other, measurer)); }
        let mut size = |how| self.content_size(b, across, how, other, measurer);
        Some(match declared {
            LengthOrAuto::MinContent => size("min-content"),
            LengthOrAuto::MaxContent => size("max-content"),
            _ => size("max-content").min(room.max(size("min-content"))),
        })
    }

    /// The content of `b` measured in one axis, with the size `how` there.
    fn content_size(&self, b: &MarginBox, across: bool, how: &str, other: Option<f32>, measurer: &mut dyn TextMeasurer) -> f32 {
        let other = other.map_or("auto".to_owned(), |v| format!("{v}px"));
        let (width, height) = if across { (how, other.as_str()) } else { (other.as_str(), how) };
        let node = self.part(b, &format!("{}; left: 0; top: 0; width: {width}; height: {height}", self.fixed_css(b)));
        let tree = compute_layout(&sheet(self.boxes, self.frame.size, vec![node]), self.frame.size, measurer);
        tree.find(LayoutNodeId(1)).map_or(0.0, |n| if across { n.content_box.width } else { n.content_box.height })
    }

    /// `b` at `x` and `y`, each the start of the border box and the size of the content.
    fn placed(&self, b: &MarginBox, edge: Edge, x: (f32, f32), y: (f32, f32)) -> LayoutInputNode {
        let shift = b.style.box_style.ext.as_deref().and_then(|e| e.extra(PropId::BaselineShift));
        let align = match b.style.box_style.misc.vertical_align {
            _ if shift == Some("center") => "unsafe center",
            VerticalAlign::Middle => "unsafe center",
            VerticalAlign::Bottom | VerticalAlign::TextBottom => "unsafe end",
            _ => "start",
        };
        self.part(b, &format!("{}; left: {}px; top: {}px; width: {}px; height: {}px; align-content: {align}",
            self.fixed_css(b), edge.rect.x + x.0, edge.rect.y + y.0, x.1, y.1))
    }

    /// What holds for a margin box whatever its size.
    fn fixed_css(&self, b: &MarginBox) -> String {
        let p = b.padding;
        format!("display: block; position: absolute; margin: 0; box-sizing: content-box; min-width: 0; min-height: 0; max-width: none; \
            max-height: none; padding: {}px {}px {}px {}px", p.top, p.right, p.bottom, p.left)
    }
}

/// Shares `room` among boxes by the sizes their contents have (§5.3.2.3, "flex fit").
fn flex_fit(ranges: &[(f32, f32)], room: f32) -> Vec<f32> {
    let (least, most): (f32, f32) = ranges.iter().fold((0.0, 0.0), |sum, r| (sum.0 + r.0, sum.1 + r.1));
    let (base, factors): (Vec<f32>, Vec<f32>) = if most <= room {
        ranges.iter().map(|r| (r.1, r.1)).unzip()
    } else if least <= room {
        ranges.iter().map(|r| (r.0, r.1 - r.0)).unzip()
    } else {
        ranges.iter().map(|r| (r.0, r.0)).unzip()
    };
    let (spare, total) = (room - base.iter().sum::<f32>(), factors.iter().sum::<f32>());
    base.iter().zip(&factors).map(|(size, factor)| {
        size + spare * if total > 0.0 { factor / total } else { 1.0 / ranges.len() as f32 }
    }).collect()
}

/// The outer sizes of the boxes along an edge of `length` (§5.3.2).
fn distribute(boxes: &mut [&mut MarginBox], length: f32) -> Vec<f32> {
    loop {
        let centre = boxes.iter().find(|b| b.slot == 1).map(|b| (b.fixed, b.range()));
        let sides: Vec<_> = boxes.iter().filter(|b| b.slot != 1).map(|b| (b.fixed, b.range())).collect();
        let middle = centre.map(|(fixed, range)| fixed.unwrap_or_else(|| {
            if sides.is_empty() { return length; }
            // With nothing in any of them all three are the same.
            if range.1 + sides.iter().map(|s| s.1.1).sum::<f32>() == 0.0 { return length / 3.0; }
            // The sides get as much each, so that the centre is in the middle: twice what the
            // one that needs more would get.
            let both = sides.iter().map(|(fixed, r)| fixed.map_or_else(|| flex_fit(&[range, (2.0 * r.0, 2.0 * r.1)], length)[1], |v| 2.0 * v));
            (length - both.fold(0.0, f32::max)).max(0.0)
        }));
        let free: Vec<_> = sides.iter().filter(|s| s.0.is_none()).map(|s| s.1).collect();
        let taken: f32 = sides.iter().filter_map(|s| s.0).sum();
        let mut shares = match middle {
            Some(middle) => vec![((length - middle) / 2.0).max(0.0); free.len()],
            None => flex_fit(&free, length - taken),
        }.into_iter();
        let sizes: Vec<f32> = boxes.iter().map(|b| match (b.slot, b.fixed) {
            (1, _) => middle.unwrap_or(0.0),
            (_, Some(fixed)) => fixed,
            _ => shares.next().unwrap_or(0.0),
        }).collect();
        // A box its limits stop is as good as one of that size, and the others share again.
        let mut again = false;
        for (b, size) in boxes.iter_mut().zip(&sizes) {
            let kept = size.min(b.most).max(b.least);
            if kept != *size {
                b.fixed = Some(kept);
                again = true;
            }
        }
        if !again { return sizes; }
    }
}
