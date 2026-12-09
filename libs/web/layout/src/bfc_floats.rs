#![forbid(unsafe_code)]

//! Block flow among floats: lays out a block container's block-level children top to
//! bottom, collapsing adjoining vertical margins and resolving clearance against the
//! floats of the block formatting context (CSS 2.1 §8.3.1, §9.5).

use crate::bfc::{
    beside_floats, box_edges, independent_box, layout_box_in_bfc, place_inline_float, Constraint, Ctx, FloatContext,
    Inner, WidthMode, EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::{AbsPending, Collapse};
use makepad_web_css::{Direction, TextAlign};
use makepad_web_types::Point;

/// Lays out the block-level children of a block container, top to bottom,
/// collapsing adjoining vertical margins.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_block_children_in_bfc<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    content_w: f32,
    definite_h: Option<f32>,
    collapse_top: bool,
    include_bottom_margin: bool,
    mt_base: (f32, Collapse, usize),
    floats: &mut FloatContext,
    origin: Point,
    parent_is_bfc: bool,
) -> Inner<'a> {
    layout_children(ctx, b, &b.children, crate::margin_trim::block_trim(b), content_w, definite_h,
        collapse_top, include_bottom_margin, mt_base, floats, origin, parent_is_bfc)
}

/// A column row contains the in-flow siblings between consecutive spanners.
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_children<'a>(
    ctx: &mut Ctx, b: &'a BoxNode<'a>, children: &'a [BoxNode<'a>], trim: crate::margin_trim::BlockTrim,
    content_w: f32, definite_h: Option<f32>, collapse_top: bool, include_bottom_margin: bool,
    mt_base: (f32, Collapse, usize), floats: &mut FloatContext, origin: Point, parent_is_bfc: bool,
) -> Inner<'a> {
    let mut inner = Inner::empty();
    let mut y = 0.0f32;
    // The margins waiting between the content placed so far and what follows.
    let mut pending = Collapse::default();
    let mut pending_has_clearance = false;
    // Nothing is placed yet: what comes still adjoins the top edge.
    let mut at_top = true;
    // Index of first float placed while adjoining the current margin group (`at_top` or between collapsed siblings).
    let mut group_float_start = mt_base.2;
    for child in children {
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
        let raw_clear_bfc = floats.clear_y(clr);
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
        let c = Constraint {
            cb_width: content_w, cb_height: definite_h, width: WidthMode::Stretch,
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
            let previous = ((adjoining || recheck_clear) && !floats.shelves.is_empty()).then(|| floats.clone());
            let mut frag = layout_box_in_bfc(ctx, child, &c, floats, at, edge, false, false, child_mt_base);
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
            if b.style.inherited.direction == Direction::Rtl && !(free > 0.0 && (edge.auto[1] || edge.auto[3])) {
                frag.margin.left = content_w - frag.size.width - edge.margin.right;
                frag.margin.right = edge.margin.right;
            }
            (frag.margin.left, frag)
        };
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
        if f.style.box_style.is_scroll_container() && matches!(child.kind, BoxKind::Block | BoxKind::Fieldset) {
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
    inner
}
