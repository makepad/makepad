#![forbid(unsafe_code)]
//! CSS Layout API. The embedder runs author code. Child requests re-enter the
//! regular formatting contexts, and only fragments selected by the result are placed.

use crate::bfc::{self, BoxEdges, Constraint, Ctx, Inner, WidthMode};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{AbsPending, Collapse, Frag, VerticalBaselines};
use crate::{LayoutInputNode, PaintableTree};
use makepad_web_css::ComputedStyle;
use makepad_web_types::{Point, Size, TextMeasurer};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LayoutOptions {
    pub blockify: bool,
    pub manual: bool,
}

#[derive(Default, Clone, Copy)]
pub struct Constraints {
    /// Inline, block in the caller's writing mode.
    pub fixed: [Option<f32>; 2],
    pub available: [Option<f32>; 2],
    pub percentage: [Option<f32>; 2],
}

pub struct Invocation<'a> {
    pub order: u32,
    pub name: &'a str,
    pub style: &'a ComputedStyle,
    pub children: Vec<(u32, &'a ComputedStyle)>,
    pub edges: [f32; 4],
    /// None for intrinsic sizing.
    pub constraints: Option<Constraints>,
}

pub struct ChildResult {
    /// Min/max contributions, or the laid-out inline and block sizes.
    pub sizes: [f32; 2],
    pub baseline: Option<f32>,
    pub fragment: Option<usize>,
}

pub enum LayoutResult {
    Intrinsic { min: f32, max: f32 },
    Fragment { inline: Option<f32>, block: f32, baseline: Option<f32>, placements: Vec<(usize, f32, f32)> },
}

pub trait LayoutWorklet {
    fn options(&self, name: &str) -> Option<LayoutOptions>;
    fn invoke(&self, call: Invocation<'_>, child: &mut dyn FnMut(usize, Option<Constraints>) -> Option<ChildResult>) -> Option<LayoutResult>;
}

/// A worklet can read arbitrary declared properties and keep state across
/// calls. Do not reuse a previous pass's fragments across author callbacks.
pub fn compute(root: &LayoutInputNode, viewport: Size, measurer: &mut dyn TextMeasurer,
    scope: &dyn LayoutWorklet, profile: Option<&mut crate::LayoutProfile>) -> PaintableTree {
    crate::layout_profiled(root, viewport, measurer, profile, Some(scope))
}

fn axes<T>(vertical: bool, [x, y]: [T; 2]) -> [T; 2] {
    if vertical { [y, x] } else { [x, y] }
}

fn invoke<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, e: BoxEdges, constraints: Option<Constraints>,
    block: Option<f32>, fragments: &mut Vec<Option<Frag<'a>>>) -> Option<LayoutResult> {
    let scope = b.worklet?;
    let name = b.style.box_style.ext.as_ref()?.layout_name.as_deref()?;
    let ws = b.style.inherited.writing_space();
    let vertical = ws.inline_is_y();
    let [bs, ie, be, is] = ws.logical_to_physical_edges();
    let sides = [e.border.top + e.padding.top, e.border.right + e.padding.right,
        e.border.bottom + e.padding.bottom, e.border.left + e.padding.left];
    let children: Vec<_> = b.children.iter().filter(|c| !c.is_out_of_flow()).collect();
    let call = Invocation {
        order: b.order, name, style: &b.style, edges: [is, ie, bs, be].map(|i| sides[i]), constraints,
        children: children.iter().map(|c| (c.order, &*c.style)).collect(),
    };
    scope.invoke(call, &mut |index, request| {
        let c = *children.get(index)?;
        let child_vertical = c.style.inherited.writing_mode().is_vertical();
        let Some(request) = request else {
            let (min, max) = if vertical {
                crate::bfc_wm::inline_contribution(ctx, b, c, block)
            } else {
                crate::sizing::outer_intrinsic_widths_with_height(ctx, c, block, None)
            };
            return Some(ChildResult { sizes: [min, max], baseline: None, fragment: None });
        };
        let [fw, fh] = axes(vertical, request.fixed);
        let [aw, ah] = axes(vertical, request.available);
        let [pw, ph] = axes(vertical, request.percentage);
        let replaced = matches!(c.kind, BoxKind::Replaced(_));
        let basis = |v: Option<f32>, inline: bool| v.and_then(|n| {
            (n >= 0. || inline || replaced).then_some(n.max(0.))
        });
        let cb_width = basis(pw.or(aw), !vertical).unwrap_or(0.);
        let cb_height = basis(ph.or(ah), vertical);
        let mut space = Constraint {
            cb_width, cb_height, width: fw.map_or(WidthMode::FitContent, |w| WidthMode::Forced(w.max(0.))),
            forced_height: fh.map(|h| h.max(0.)), independent: true,
        };
        // Available space limits fit-content; a distinct percentage basis
        // does not change the space available to an auto-sized child.
        let style = &c.style.box_style;
        if !style.width.has_percent() && !style.limits.min_width.has_percent() && !style.limits.max_width.has_percent() {
            if let Some(w) = aw { space.cb_width = w.max(0.); }
        }
        if child_vertical && style.height.is_auto() && !style.limits.min_height.has_percent() && !style.limits.max_height.has_percent() {
            if let Some(h) = ah { space.cb_height = Some(h.max(0.)); }
        }
        let f = bfc::layout_box(ctx, c, &space);
        let baseline = if child_vertical != vertical { None }
            else if vertical { f.vertical_baselines.map(|v| if ws.mode.is_block_rtl() { f.size.width - v.first } else { v.first }) }
            else { f.first_baseline };
        let sizes = axes(vertical, [f.size.width, f.size.height]);
        let index = fragments.len();
        fragments.push(Some(f));
        Some(ChildResult { sizes, baseline, fragment: Some(index) })
    })
}

pub(crate) fn intrinsic(ctx: &mut Ctx, b: &BoxNode<'_>, block: Option<f32>) -> Option<(f32, f32)> {
    let e = bfc::box_edges(&b.style, 0.);
    let LayoutResult::Intrinsic { min, max } = invoke(ctx, b, e, None, block, &mut Vec::new())? else { return None };
    let extra = if b.style.inherited.writing_mode().is_vertical() { e.pb_height() } else { e.pb_width() };
    Some(((min.min(max) - extra).max(0.), (max - extra).max(0.)))
}

pub(crate) fn layout<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, e: BoxEdges, inline: f32, block: Option<f32>,
    limits: (f32, f32)) -> Option<(Inner<'a>, Option<f32>)> {
    let ws = b.style.inherited.writing_space();
    let vertical = ws.inline_is_y();
    let [pi, pb] = axes(vertical, [e.pb_width(), e.pb_height()]);
    let fixed = [Some(inline + pi), block.map(|v| v + pb)];
    let constraints = Constraints { fixed, available: fixed, percentage: [Some(inline), block] };
    let mut fragments = Vec::new();
    let LayoutResult::Fragment { inline: manual, block: auto, baseline, placements } =
        invoke(ctx, b, e, Some(constraints), block, &mut fragments)? else { return None };
    let manual = manual.map(|size| (size - pi).max(0.));
    let inline = manual.unwrap_or(inline);
    let mut inner = Inner::empty();
    inner.collapse_through = false;
    inner.height = (auto - pb).max(0.);
    inner.content_min_height = inner.height;
    let used = block.unwrap_or_else(|| bfc::clamp(inner.height, limits.0, limits.1));
    let origin = Point::new(e.padding.left + e.border.left, e.padding.top + e.border.top);
    inner.first_baseline = baseline.map(|v| v - if vertical { origin.x } else { origin.y });
    inner.last_baseline = inner.first_baseline;
    for (index, i, j) in placements {
        let mut child = fragments.get_mut(index)?.take()?;
        let [ci, cb] = axes(vertical, [child.size.width, child.size.height]);
        let i = if ws.mode.is_inline_reversed(ws.dir) { inline + pi - i - ci } else { i };
        let j = if ws.mode.is_block_rtl() { used + pb - j - cb } else { j };
        let [x, y] = axes(vertical, [i, j]);
        child.pos = Point::new(x - origin.x, y - origin.y);
        inner.children.push(child);
    }
    for child in b.children.iter().filter(|c| c.is_out_of_flow()) {
        inner.abs.push(AbsPending::new(child, Point::ZERO));
    }
    Some((inner, manual))
}

pub(crate) fn vertical<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>, e: BoxEdges, inline: f32, block: Option<f32>,
    limits: (f32, f32), parallel: bool) -> Option<Frag<'a>> {
    let (inner, manual) = layout(ctx, b, e, inline, block, limits)?;
    let inline = manual.unwrap_or(inline);
    let used = block.unwrap_or_else(|| bfc::clamp(inner.height, limits.0, limits.1));
    let mut f = Frag::new(b);
    f.size = Size::new(used + e.pb_width(), inline + e.pb_height());
    f.definite_height = true;
    f.margin = e.margin;
    f.padding = e.padding;
    f.border = e.border;
    let rl = b.style.inherited.writing_mode().is_block_rtl();
    let m = if !parallel { [e.margin.top, e.margin.bottom] }
        else if rl { [e.margin.right, e.margin.left] } else { [e.margin.left, e.margin.right] };
    [f.mt, f.mb] = m.map(Collapse::of);
    let origin = Point::new(e.padding.left + e.border.left, e.padding.top + e.border.top);
    f.children = inner.children;
    for c in &mut f.children { c.pos = Point::new(c.pos.x + origin.x, c.pos.y + origin.y); }
    f.abs = inner.abs;
    for a in &mut f.abs { a.static_pos = origin; }
    f.vertical_baselines = inner.first_baseline.map(|v| {
        let first = if rl { f.size.width - (v + origin.x) } else { v + origin.x };
        VerticalBaselines { first, last: first }
    });
    Some(f)
}
