#![forbid(unsafe_code)]

//! Block flow among floats: lays out a block container's block-level children top to
//! bottom, collapsing adjoining vertical margins and resolving clearance against the
//! floats of the block formatting context (CSS 2.1 §8.3.1, §9.5).

use crate::align_util::BlockJustify;
use crate::bfc::{
    beside_floats, box_edges, clamp, independent_box, layout_box_in_bfc, min_max, place_inline_float, Constraint, Ctx,
    FloatContext, Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{AbsPending, Collapse};
use makepad_web_css::{Direction, TextAlign};
use makepad_web_types::Point;

/// Lays out the block-level children of a block container, top to bottom,
/// collapsing adjoining vertical margins.
/// A column row contains the in-flow siblings between consecutive spanners.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_children<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, children: &'a [BoxNode<'a>], trim: crate::margin_trim::BlockTrim,
    content_w: f32, definite_h: Option<f32>, percent_quirk: Option<f32>, collapse_top: bool, include_bottom_margin: bool,
    mt_base: (f32, Collapse, usize), floats: &mut FloatContext, origin: Point, parent_is_bfc: bool,
) -> Inner<'a> {
    let mut flow = Flow {
        b, children, trim, content_w, definite_h, percent_quirk, collapse_top, include_bottom_margin, mt_base,
        origin, parent_is_bfc, inner: Inner::empty(), y: 0., pending: Collapse::default(),
        pending_has_clearance: false, at_top: true, group_float_start: mt_base.2,
    };
    let mut stack = Vec::new();
    let mut outer_floats = Vec::new();
    let mut returned = None;
    loop {
        match advance(ctx, flow, floats, returned) {
            Advance::Descend(parent, block) => {
                if block.independent { outer_floats.push(std::mem::take(floats)); }
                flow = Flow {
                    b: block.b, children: &block.b.children, trim: crate::margin_trim::block_trim(block.b),
                    content_w: block.content_w, definite_h: block.child_cb_h, percent_quirk: block.percent_quirk,
                    collapse_top: block.collapse_top, include_bottom_margin: block.include_bottom_margin,
                    mt_base: block.block_mt_base, origin: block.bfc_origin, parent_is_bfc: block.independent,
                    inner: Inner::empty(), y: 0., pending: Collapse::default(), pending_has_clearance: false,
                    at_top: true, group_float_start: block.block_mt_base.2,
                };
                stack.push((parent, block));
                returned = None;
            }
            Advance::Done(inner) => {
                let Some((parent, block)) = stack.pop() else { return inner };
                let independent = block.independent;
                returned = Some(crate::bfc::resume_box(ctx, block, floats, inner));
                if independent { *floats = outer_floats.pop().unwrap(); }
                flow = parent;
            }
        }
    }
}

struct Flow<'a> {
    b: &'a BoxNode<'a>,
    children: &'a [BoxNode<'a>],
    trim: crate::margin_trim::BlockTrim,
    content_w: f32,
    definite_h: Option<f32>,
    percent_quirk: Option<f32>,
    collapse_top: bool,
    include_bottom_margin: bool,
    mt_base: (f32, Collapse, usize),
    origin: Point,
    parent_is_bfc: bool,
    inner: Inner<'a>,
    y: f32,
    /// Margins between the content placed so far and what follows.
    pending: Collapse,
    pending_has_clearance: bool,
    /// Everything so far still adjoins the top edge.
    at_top: bool,
    /// First float placed while adjoining the current margin group.
    group_float_start: usize,
}

enum Advance<'a> {
    Descend(Flow<'a>, crate::bfc::Block<'a>),
    Done(Inner<'a>),
}

fn advance<'a>(ctx: &mut Ctx, flow: Flow<'a>, floats: &mut FloatContext,
    mut returned: Option<crate::paintable::Frag<'a>>) -> Advance<'a> {
    let Flow { b, children, trim, content_w, definite_h, percent_quirk, collapse_top, include_bottom_margin,
        mt_base, origin, parent_is_bfc, mut inner, mut y, mut pending, mut pending_has_clearance, mut at_top,
        mut group_float_start } = flow;
    for (index, child) in children.iter().enumerate() {
        if child.is_out_of_flow() {
            let rtl = b.style.inherited.direction == Direction::Rtl;
            let sy = y + pending.value();
            let sx = if child.static_inline {
                // CSS 2.1 §10.3.7: hypothetical inline static position respects
                // active floats and parent `text-align`.
                let (band_l, band_w) = floats.band(origin, sy, 0.5, content_w);
                match b.style.inherited.text_align {
                    TextAlign::Left => band_l,
                    TextAlign::Right => band_l + band_w,
                    TextAlign::Center => band_l + band_w * 0.5,
                    TextAlign::End => if rtl { band_l } else { band_l + band_w },
                    TextAlign::Start | TextAlign::Justify => {
                        if rtl { band_l + band_w } else { band_l }
                    }
                }
            } else if rtl {
                content_w
            } else {
                0.0
            };
            let mut p = AbsPending::new(child, Point::new(sx, sy));
            p.rtl_static = rtl;
            inner.abs.push(p);
            continue;
        }
        if child.is_float() {
            let f = place_inline_float(ctx, child, floats, origin, content_w, definite_h,
                                       y + pending.value(), 0.0, 0.0);
            inner.children.push(f);
            continue;
        }
        child.stretch_adjoin.set(crate::sizing_l4::adjoin_bits(collapse_top, include_bottom_margin));
        let clr = child.style.box_style.clear;
        // A resumed child started with an empty shelf. Its own floats
        // participate in subsequent siblings, never in its own clearance.
        let raw_clear_bfc = if returned.is_some() { f32::NEG_INFINITY } else { floats.clear_y(clr) };
        let raw_edge = box_edges(&child.style, content_w);
        let edge = crate::margin_trim::trim_edge(raw_edge, trim, at_top);
        let mut top_margin = if at_top && collapse_top { 0.0 } else { pending.join(Collapse::of(edge.margin.top)).value() };
        // CSS 2.1 §9.5.2: compare against the hypothetical border-top position assuming
        // `clear: none`. A matching float introduced inside an adjoining top-collapsing
        // group moves down WITH the collapsed margin, so it always requires clearance.
        let mut clear_y = if raw_clear_bfc.is_finite() {
            let adjoining_float_bottom = if at_top && collapse_top {
                floats.clear_y_from(clr, group_float_start)
            } else {
                f32::NEG_INFINITY
            };
            let hyp_bfc_y = if at_top && collapse_top {
                mt_base.0 + mt_base.1.join(inner.mt).join(Collapse::of(edge.margin.top)).value()
            } else {
                origin.y + y + top_margin
            };
            if adjoining_float_bottom.is_finite() || raw_clear_bfc > hyp_bfc_y + EPS {
                raw_clear_bfc - origin.y
            } else {
                f32::NEG_INFINITY
            }
        } else {
            f32::NEG_INFINITY
        };
        let mut top = (y + top_margin).max(clear_y);
        let justify = crate::align_util::block_justify_self(child, b);
        let width = match justify {
            BlockJustify::Align(..) => WidthMode::FitContent,
            // An explicit `stretch` fills the line with an orthogonal flow too.
            BlockJustify::Stretch if child.style.inherited.writing_mode().is_vertical()
                && child.style.box_style.width.is_auto() && !edge.auto[1] && !edge.auto[3]
                && !matches!(child.kind, BoxKind::Replaced(_) | BoxKind::Table) => {
                let (cs, pb) = (&child.style.box_style, edge.pb_width());
                let (lo, hi) = min_max(&cs.limits.min_width, &cs.limits.max_width, Some(content_w), pb, cs.limits.box_sizing);
                WidthMode::Forced(clamp(content_w - edge.margin.horizontal() - pb, lo, hi) + pb)
            }
            _ => WidthMode::Stretch,
        };
        let cb_height = definite_h.or_else(|| percent_quirk.filter(|_| {
            let style = &child.style.box_style;
            child.height_quirk || style.height.has_percent()
                || style.limits.min_height.has_percent() || style.limits.max_height.has_percent()
        }));
        let c = Constraint {
            cb_width: content_w, cb_height, width,
            forced_height: None, independent: false,
        };
        let (x, mut f) = if (independent_box(child) || matches!(child.kind, BoxKind::Replaced(_))) && !floats.shelves.is_empty() {
            let rtl = b.style.inherited.direction == Direction::Rtl;
            beside_floats(ctx, child, c, floats, origin, &mut top, &edge, rtl, parent_is_bfc)
        } else {
            let at = Point::new(origin.x, origin.y + top);
            let child_mt_base = if at_top && collapse_top {
                (mt_base.0, mt_base.1.join(inner.mt).join(Collapse::of(edge.margin.top)), group_float_start)
            } else {
                (origin.y + y, pending.join(Collapse::of(edge.margin.top)), floats.shelves.len())
            };
            // A descendant's top margin may collapse through this child's
            // border. Its BFC coordinates must use the final, collapsed top.
            let check_child_mt = !child.children.is_empty() && !independent_box(child)
                && edge.border.top == 0.0 && edge.padding.top == 0.0;
            let adjoining = check_child_mt && !(at_top && collapse_top);
            let recheck_clear = check_child_mt && at_top && collapse_top && raw_clear_bfc.is_finite();
            let previous = (returned.is_none() && (adjoining || recheck_clear)
                && (!floats.shelves.is_empty() || !floats.exclusions.is_empty())).then(|| floats.clone());
            let mut frag = if let Some(frag) = returned.take() {
                frag
            } else if !child.children.is_empty() && matches!(child.kind, BoxKind::Block)
                && !child.inline_content && !child.style.inherited.writing_mode().is_vertical()
                && child.worklet.is_none() && child.marker.is_none() && !child.has_exclusions
                && !child.style.box_style.ext.as_ref().is_some_and(|e| e.marker_picture.is_some())
                && floats.shelves.is_empty() && floats.exclusions.is_empty()
            {
                match crate::bfc::start_box(ctx, child, &c, floats, at, edge, Default::default(), child_mt_base, true) {
                    crate::bfc::Step::Ready(frag) => frag,
                    crate::bfc::Step::Descend(block) => {
                        let parent = Flow {
                            b, children: &children[index..], trim, content_w, definite_h, percent_quirk, collapse_top,
                            include_bottom_margin, mt_base, origin, parent_is_bfc, inner, y, pending,
                            pending_has_clearance, at_top, group_float_start,
                        };
                        return Advance::Descend(parent, block);
                    }
                }
            } else {
                layout_box_in_bfc(ctx, child, &c, floats, at, edge, false, false, child_mt_base)
            };
            if adjoining || recheck_clear {
                let adjoining_float_bottom = if at_top && collapse_top {
                    floats.clear_y_from(clr, group_float_start)
                } else {
                    f32::NEG_INFINITY
                };
                let hyp_bfc_y = if at_top && collapse_top {
                    mt_base.0 + mt_base.1.join(inner.mt).join(frag.mt).value()
                } else {
                    top_margin = pending.join(frag.mt).value();
                    origin.y + y + top_margin
                };
                clear_y = if raw_clear_bfc.is_finite()
                    && (adjoining_float_bottom.is_finite() || raw_clear_bfc > hyp_bfc_y + EPS)
                {
                    raw_clear_bfc - origin.y
                } else {
                    f32::NEG_INFINITY
                };
                let actual = (y + top_margin).max(clear_y);
                if (actual - top).abs() > EPS {
                    if let Some(snapshot) = previous {
                        *floats = snapshot;
                        let at = Point::new(origin.x, origin.y + actual);
                        frag = layout_box_in_bfc(ctx, child, &c, floats, at, edge, false, false, child_mt_base);
                    } else {
                        // This was an empty shelf. All the new exclusions
                        // move with the child and its lines keep their breaks.
                        let delta = actual - top;
                        for (_, rect) in &mut floats.shelves { rect.y += delta }
                        floats.last_top += delta;
                        floats.cleared.x += delta;
                        floats.cleared.y += delta;
                    }
                    top = actual;
                }
            }
            let free = content_w - frag.size.width - edge.margin.horizontal();
            if let BlockJustify::Align(factor, safe) = justify {
                frag.margin.left = edge.margin.left + crate::align_util::block_justify_offset(free, edge.auto[3], edge.auto[1], factor, safe);
                frag.margin.right = content_w - frag.size.width - frag.margin.left;
            } else if b.style.inherited.direction == Direction::Rtl && !(free > 0.0 && (edge.auto[1] || edge.auto[3])) {
                frag.margin.left = content_w - frag.size.width - edge.margin.right;
                frag.margin.right = edge.margin.right;
            }
            (frag.margin.left, frag)
        };
        if let Some((start, end)) = child.style.box_style.block_step_margins(f.size.height, f.margin.top, f.margin.bottom) {
            f.margin.top = start;
            f.margin.bottom = end;
            f.mt = Collapse::of(start);
            f.mb = Collapse::of(end);
            f.collapse_through = false;
        }
        crate::margin_trim::trim_frag(&mut f, trim, at_top, raw_edge.margin.top);
        // Clearance (CSS 2.1 §9.5.2) separates the child's margins from
        // what comes before; if it collapses through itself, its margins still
        // collapse with following siblings but NOT with the parent's bottom margin (§8.3.1).
        let cleared = clear_y.is_finite();
        if cleared && f.collapse_through {
            f.pos = Point::new(x, top);
            y = top - f.mt.value();
            at_top = false;
            pending = f.mt.join(f.mb);
            pending_has_clearance = true;
            group_float_start = floats.shelves.len();
            if inner.first_baseline.is_none() {
                inner.first_baseline = f.first_baseline.map(|v| v + f.pos.y);
            }
            if let Some(v) = f.last_baseline {
                inner.last_baseline = Some(v + f.pos.y);
            }
            inner.children.push(f);
            continue;
        }
        if cleared {
            f.collapse_through = false;
        }
        if top > y + top_margin || cleared {
            y = top - top_margin;
            if at_top && collapse_top { y -= f.mt.value() }
            at_top = false;
            group_float_start = floats.shelves.len();
        }
        if f.collapse_through {
            let both = f.mt.join(f.mb);
            if at_top && collapse_top {
                inner.mt = inner.mt.join(both);
                f.pos = Point::new(x, 0.0);
            } else {
                // Its top border edge sits where a following box's would.
                f.pos = Point::new(x, y + pending.join(f.mt).value());
                pending = pending.join(both);
            }
            if inner.first_baseline.is_none() {
                inner.first_baseline = f.first_baseline.map(|v| v + f.pos.y);
            }
            if let Some(v) = f.last_baseline {
                inner.last_baseline = Some(v + f.pos.y);
            }
            inner.children.push(f);
            continue;
        }
        if at_top && collapse_top {
            inner.mt = inner.mt.join(f.mt);
        } else {
            y += pending.join(f.mt).value();
        }
        at_top = false;
        group_float_start = floats.shelves.len();
        f.pos = Point::new(x, y);
        if inner.first_baseline.is_none() {
            inner.first_baseline = f.first_baseline.map(|v| v + y);
        }
        let bs = &f.style.box_style;
        if bs.is_scroll_container() && !bs.has_layout_containment() && matches!(child.kind, BoxKind::Block | BoxKind::Fieldset) {
            inner.last_baseline = Some(y + f.size.height + f.margin.bottom);
        } else if let Some(v) = f.last_baseline {
            inner.last_baseline = Some(v + y);
        }
        y += f.size.height;
        pending = f.mb;
        pending_has_clearance = f.mb_has_clearance;
        inner.children.push(f);
    }
    crate::margin_trim::trim_end(trim, at_top && collapse_top, &mut pending, &mut inner.mt, y, &mut inner.children);
    if at_top && collapse_top {
        // Only margins inside: they all went up through the top edge.
    } else if include_bottom_margin || pending_has_clearance {
        y += pending.value();
    } else {
        // Normal-flow block with no bottom border/padding stops at the last child's
        // bottom border edge (CSS 2.1 §10.6.3); the caller decides whether `inner.mb`
        // collapses with the parent's bottom margin (CSS 2.1 §8.3.1).
        inner.mb = pending;
    }
    inner.mb_has_clearance = false;
    inner.height = y.max(0.0);
    inner.collapse_through = at_top;
    Advance::Done(inner)
}
