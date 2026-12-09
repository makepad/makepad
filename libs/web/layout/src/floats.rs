//! Float placement: the exclusion shelves of a block formatting context and
//! the placement of boxes beside them.

use crate::bfc::{box_edges, center_with_auto_margins, clamp, content_size, layout_box, min_max, outer_intrinsic_widths, BoxEdges, Constraint, Ctx, WidthMode, EPS};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::Frag;
use makepad_web_css::{Clear, Float, LengthOrAuto};
use makepad_web_types::{Point, Rect};

/// Exclusions are stored in the coordinates of the BFC that owns them.
#[derive(Clone)]
pub(crate) struct FloatContext {
    pub(crate) shelves: Vec<(Float, Rect)>,
    pub(crate) last_top: f32,
    pub(crate) cleared: Point, // bottom edges of retired left and right shelves
}

impl Default for FloatContext {
    fn default() -> Self {
        Self {
            shelves: Vec::new(),
            last_top: f32::NEG_INFINITY,
            cleared: Point::new(f32::NEG_INFINITY, f32::NEG_INFINITY),
        }
    }
}

impl FloatContext {
    pub(crate) fn clear_y(&self, clear: Clear) -> f32 {
        if clear == Clear::None { return f32::NEG_INFINITY }
        let mut bottom = match clear {
            Clear::Left => self.cleared.x, Clear::Right => self.cleared.y,
            _ => self.cleared.x.max(self.cleared.y),
        };
        for &(side, rect) in &self.shelves {
            if clear == Clear::Both || matches!((clear, side), (Clear::Left, Float::Left) | (Clear::Right, Float::Right)) {
                bottom = bottom.max(rect.bottom());
            }
        }
        bottom
    }

    pub(crate) fn clear_y_from(&self, clear: Clear, from_idx: usize) -> f32 {
        if clear == Clear::None || from_idx >= self.shelves.len() {
            return f32::NEG_INFINITY;
        }
        let mut bottom = f32::NEG_INFINITY;
        for &(side, rect) in &self.shelves[from_idx..] {
            if clear == Clear::Both || matches!((clear, side), (Clear::Left, Float::Left) | (Clear::Right, Float::Right)) {
                bottom = bottom.max(rect.bottom());
            }
        }
        bottom
    }

    /// [`Self::band`] with `y` in the coordinates of the context.
    /// Zero/negative-width floats (`width <= 0`) do not exclude lines or BFCs;
    /// zero-height positive-width floats still exclude boxes that strictly straddle their `y`.
    fn band_at(&self, origin: Point, y: f32, height: f32, width: f32, limit: usize, max_y: f32) -> (f32, f32, bool) {
        let (mut left, mut right) = (origin.x, origin.x + width);
        let mut hit = false;
        for (idx, &(side, r)) in self.shelves.iter().enumerate() {
            if idx >= limit && r.y > max_y {
                continue;
            }
            if r.width > 0.0 && r.y < y + height.max(EPS) && r.bottom() > y {
                hit = true;
                if side == Float::Left { left = left.max(r.right()) } else { right = right.min(r.x) }
            }
        }
        (left - origin.x, (right - left).max(0.0), hit)
    }

    /// Raw overlapping left-float right edge and right-float left edge (in BFC coords)
    /// across `[top, top + height)`, ignoring zero-width floats.
    fn raw_edges(&self, top: f32, height: f32) -> (Option<f32>, Option<f32>) {
        let (mut fl, mut fr): (Option<f32>, Option<f32>) = (None, None);
        for &(side, r) in &self.shelves {
            if r.width > 0.0 && r.y < top + height.max(EPS) && r.bottom() > top {
                if side == Float::Left {
                    fl = Some(fl.map_or(r.right(), |v| v.max(r.right())));
                } else {
                    fr = Some(fr.map_or(r.x, |v| v.min(r.x)));
                }
            }
        }
        (fl, fr)
    }

    /// Left edge and available width relative to the local content box.
    pub(crate) fn band(&self, origin: Point, y: f32, height: f32, width: f32) -> (f32, f32) {
        let (l, w, _) = self.band_at(origin, origin.y + y, height, width, self.shelves.len(), f32::INFINITY);
        (l, w)
    }

    /// Like [`Self::band`], ignoring floats pushed below `y` after `limit` shelves existed.
    pub(crate) fn band_for_line(&self, origin: Point, y: f32, height: f32, width: f32, limit: usize) -> (f32, f32) {
        let top = origin.y + y;
        let (l, w, _) = self.band_at(origin, top, height, width, limit, top + EPS);
        (l, w)
    }

    /// Find a band that can hold a line or an independent formatting context.
    ///
    /// The walk down the shelves stays in the coordinates of the context: `(bottom -
    /// origin.y) + origin.y` can round to just above `bottom`, and a walk in local
    /// coordinates would then step to the same shelf for ever. Each step here moves to a
    /// lower shelf bottom, so there are at most as many steps as shelves.
    pub(crate) fn fit(&self, origin: Point, y: &mut f32, h: f32, w: f32, need: f32) -> (f32, f32) {
        self.fit_for_line(origin, y, h, w, need, self.shelves.len())
    }

    pub(crate) fn fit_for_line(&self, origin: Point, y: &mut f32, h: f32, w: f32, need: f32, limit: usize) -> (f32, f32) {
        if !self.shelves.is_empty() { *y = y.max(self.cleared.x.max(self.cleared.y) - origin.y) }
        let mut top = origin.y + *y;
        let init_top = top;
        loop {
            let (left, avail, hit) = self.band_at(origin, top, h, w, limit, init_top + EPS);
            let next = self
                .shelves
                .iter()
                .enumerate()
                .filter(|&(idx, (_, r))| r.width > 0.0 && (idx < limit || r.y <= init_top + EPS))
                .map(|(_, (_, r))| r.bottom())
                .filter(|v| *v > top)
                .min_by(f32::total_cmp);
            match next {
                Some(next) if (avail < w || (w <= EPS && hit)) && avail + EPS < need => {
                    top = next;
                    *y = top - origin.y;
                }
                _ => return (left, avail),
            }
        }
    }

    /// Places a float according to CSS 2.1 §9.5.1 Rules 1, 2, 3, and 7, including
    /// floats in the same BFC that lie outside the float's containing block.
    #[allow(clippy::too_many_arguments)]
    fn place_float(&self, side: Float, origin: Point, y: &mut f32, h: f32, cb_w: f32, w: f32, raw_w: f32) -> f32 {
        if !self.shelves.is_empty() {
            *y = y.max(self.cleared.x.max(self.cleared.y) - origin.y);
        }
        let mut top = origin.y + *y;
        let cb_left = origin.x;
        let cb_right = origin.x + cb_w;
        loop {
            let mut left_edge = cb_left;
            let mut right_edge = cb_right;
            let mut left_floats = false;
            let mut right_floats = false;
            let mut min_right_x = f32::INFINITY;
            let mut max_left_right = f32::NEG_INFINITY;
            let mut next_bottom: Option<f32> = None;
            for &(s, r) in &self.shelves {
                if r.width <= 0.0 {
                    continue;
                }
                if r.y < top + h.max(EPS) && r.bottom() > top {
                    if r.bottom() > top {
                        next_bottom = Some(next_bottom.map_or(r.bottom(), |b| b.min(r.bottom())));
                    }
                    if s == Float::Left {
                        left_floats = true;
                        left_edge = left_edge.max(r.right());
                        max_left_right = max_left_right.max(r.right());
                    } else {
                        right_floats = true;
                        right_edge = right_edge.min(r.x);
                        min_right_x = min_right_x.min(r.x);
                    }
                }
            }
            let x = if side == Float::Right { right_edge - w } else { left_edge };
            // Rule 3: left float's right outer edge may not be right of any overlapping right float's left edge
            // (and vice versa), even if the opposite float lies outside the containing block.
            let rule3_conflict = if side == Float::Left {
                right_floats && x + raw_w > min_right_x + EPS
            } else {
                left_floats && (x + w - raw_w) < max_left_right - EPS
            };
            // Rule 7: a left float with another left float to its left may not stick out past CB right
            // (and symmetrically for right floats).
            let rule7_conflict = if side == Float::Left {
                x + raw_w > cb_right + EPS && self.shelves.iter().any(|&(s, r)| {
                    s == Float::Left && r.width > 0.0
                        && r.y < top + h.max(EPS) && r.bottom() > top && r.x < x + EPS
                })
            } else {
                (x + w - raw_w) < cb_left - EPS && self.shelves.iter().any(|&(s, r)| {
                    s == Float::Right && r.width > 0.0
                        && r.y < top + h.max(EPS) && r.bottom() > top && r.right() > x + w - EPS
                })
            };
            if (rule3_conflict || rule7_conflict) && next_bottom.is_some() {
                top = next_bottom.unwrap();
                *y = top - origin.y;
                continue;
            }
            return x - origin.x;
        }
    }

    pub(crate) fn add(&mut self, side: Float, rect: Rect) {
        self.last_top = rect.y;
        // A row of adjacent floats has one exclusion edge.
        if rect.width > 0.0 && rect.height > 0.0 {
            if let Some((s, last)) = self.shelves.last_mut() {
                if *s == side && last.width > 0.0 && last.height > 0.0 && last.y == rect.y && last.height == rect.height &&
                    (last.right() == rect.x || rect.right() == last.x) {
                    last.width += rect.width;
                    last.x = last.x.min(rect.x);
                    return
                }
            }
        }
        self.shelves.push((side, rect));
    }
}

pub(crate) fn place_inline_float<'a>(
    ctx: &mut Ctx, child: &'a BoxNode<'a>, floats: &mut FloatContext, origin: Point,
    width: f32, cb_height: Option<f32>, from: f32, occupied: f32, line_height: f32,
) -> Frag<'a> {
    let c = Constraint { cb_width: width, cb_height, width: WidthMode::FitContent, forced_height: None, independent: true };
    let mut f = layout_box(ctx, child, &c);
    let raw_w = f.size.width + f.margin.horizontal();
    let w = raw_w.max(0.0);
    let h = (f.size.height + f.margin.vertical()).max(0.0);
    let side = child.style.box_style.float;
    let mut y = from.max(floats.last_top - origin.y).max(floats.clear_y(child.style.box_style.clear) - origin.y);
    if floats.shelves.len() >= 2048 {
        floats.cleared = Point::new(floats.clear_y(Clear::Left), floats.clear_y(Clear::Right));
        floats.shelves.clear();
        y = y.max(floats.cleared.x.max(floats.cleared.y) - origin.y);
    }
    if occupied > 0.0 && y < from + line_height && occupied + w > floats.band(origin, y, h, width).1 + EPS {
        y = from + line_height;
    }
    let x = floats.place_float(side, origin, &mut y, h, width, w, raw_w);
    floats.add(side, Rect::new(origin.x + x, origin.y + y, w, h));
    let pos_x = if side == Float::Right { x + w - f.size.width - f.margin.right } else { x + f.margin.left };
    f.pos = Point::new(pos_x, y + f.margin.top);
    f
}

/// Align an independent box (new BFC, table, or block replaced element) in the
/// exclusion band that spans its height (CSS 2.1 §9.5). Returns `(border_box_x, frag)`
/// relative to `origin.x`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn beside_floats<'a>(
    ctx: &mut Ctx, child: &'a BoxNode<'a>, constraint: Constraint, floats: &FloatContext,
    origin: Point, top: &mut f32, edge: &BoxEdges, rtl: bool, parent_is_bfc: bool,
) -> (f32, Frag<'a>) {
    let bs = &child.style.box_style;
    let cb = constraint.cb_width;
    let pb = edge.pb_width();
    let (min, max) = min_max(&bs.min_width, &bs.max_width, Some(cb), pb, bs.box_sizing);
    let specified = content_size(&bs.width, Some(cb), pb, bs.box_sizing);
    let (lo, hi) = outer_intrinsic_widths(ctx, child);
    // A `width: stretch` box fills the band beside the floats like an auto-width block, replaced or not.
    let replaced = matches!(child.kind, BoxKind::Replaced(_)) && !matches!(bs.width, LengthOrAuto::Stretch(None));
    let min_border = if matches!(child.kind, BoxKind::Table) {
        specified.map_or((lo - edge.margin.horizontal()).max(0.0), |w| clamp(w, min, max) + pb)
    } else if replaced {
        (lo - edge.margin.horizontal()).max(0.0)
    } else {
        specified.map_or(min + pb, |w| clamp(w, min, max) + pb)
    };
    let mut height = EPS;
    let mut cur_top = origin.y + *top;
    loop {
        let (fl, fr) = floats.raw_edges(cur_top, height);
        let next = floats
            .shelves
            .iter()
            .filter(|(_, r)| r.width > 0.0 && r.y < cur_top + height.max(EPS) && r.bottom() > cur_top)
            .map(|(_, r)| r.bottom())
            .min_by(f32::total_cmp);
        let ml = if edge.auto[3] { 0.0 } else { edge.margin.left };
        let mr = if edge.auto[1] { 0.0 } else { edge.margin.right };
        let cb_l = origin.x;
        let cb_r = origin.x + cb;
        let (bx0, bx1, overlaps) = if specified.is_some() || replaced {
            let bw = min_border;
            if rtl {
                let mut x1 = cb_r - mr;
                if let Some(rf) = fr {
                    x1 = x1.min(rf);
                }
                let x0 = x1 - bw;
                let cb_l_eff = cb_l + ml.min(0.0);
                let bad = fl.is_some_and(|lf| x0 < lf - EPS)
                    || (fr.is_some() && x0 < cb_l_eff - EPS);
                (x0, x1, bad)
            } else {
                let mut x0 = cb_l + ml;
                if let Some(lf) = fl {
                    x0 = x0.max(lf);
                }
                let x1 = x0 + bw;
                let cb_r_eff = cb_r - mr.min(0.0);
                let bad = fr.is_some_and(|rf| x1 > rf + EPS)
                    || (fl.is_some() && x1 > cb_r_eff + EPS);
                (x0, x1, bad)
            }
        } else {
            // Auto-width BFC or table beside floats (CSS 2.1 §9.5 & §10.3.3):
            // negative margins prop up the minimum border-box width to `-(ml + mr)`
            // without pulling the border-box outside the clear float band, and an
            // overconstrained line-end margin runs off the line-end edge rather than
            // colliding with a line-start float.
            // At the formatting-context root the exclusion band ends at the
            // root's own content edges. An intervening normal-flow wrapper can
            // use its negative margins on the side without a float.
            let (fl, fr) = if parent_is_bfc && (fl.is_some() || fr.is_some()) {
                (Some(fl.map_or(cb_l, |lf| lf.max(cb_l))), Some(fr.map_or(cb_r, |rf| rf.min(cb_r))))
            } else { (fl, fr) };
            let (mut zfl, mut zfr) = (fl, fr);
            for &(side, r) in &floats.shelves {
                if r.width == 0.0 && r.height > 0.0 && r.y < cur_top + height.max(EPS) && r.bottom() > cur_top {
                    if side == Float::Left {
                        zfl = Some(zfl.map_or(r.right(), |v| v.max(r.right())));
                    } else {
                        zfr = Some(zfr.map_or(r.x, |v| v.min(r.x)));
                    }
                }
            }
            let x0 = zfl.map_or(cb_l + ml, |lf| (cb_l + ml).max(lf));
            let x1 = zfr.map_or(cb_r - mr, |rf| (cb_r - mr).min(rf));
            let req = min_border.max((-ml - mr).max(0.0));
            let bad = if fl.is_none() && fr.is_none() {
                false
            } else if rtl {
                let end_edge = zfl.map_or(cb_l + ml.min(0.0), |lf| (cb_l + ml.min(0.0)).max(lf));
                x1 - req < end_edge - EPS
            } else {
                let end_edge = zfr.map_or(cb_r - mr.min(0.0), |rf| (cb_r - mr.min(0.0)).min(rf));
                x0 + req > end_edge + EPS
            };
            (x0, x1, bad)
        };
        if overlaps {
            if let Some(n) = next {
                cur_top = n;
                *top = cur_top - origin.y;
                continue;
            }
        }
        let mut c = constraint;
        let band_w = (bx1 - bx0).max(0.0);
        if (fl.is_some() || fr.is_some()) && specified.is_none() && !replaced {
            let mut width = band_w.max(min_border);
            if matches!(child.kind, BoxKind::Table) {
                width = width.min((hi - edge.margin.horizontal()).max(0.0));
            }
            c.width = WidthMode::Forced(clamp(width - pb, min, max) + pb);
        }
        let mut f = layout_box(ctx, child, &c);
        if f.size.height > height && floats.raw_edges(cur_top, f.size.height) != (fl, fr) {
            height = f.size.height;
            continue;
        }
        let x = if (fl.is_some() || fr.is_some()) && (edge.auto[3] || edge.auto[1]) {
            let mut margins = box_edges(&child.style, cb);
            let band_l = fl.map_or(cb_l, |lf| cb_l.max(lf));
            let band_r = fr.map_or(cb_r, |rf| cb_r.min(rf));
            center_with_auto_margins(&mut margins, (band_r - band_l).max(0.0), f.size.width);
            f.margin = margins.margin;
            (band_l - origin.x) + f.margin.left
        } else if fl.is_none() && fr.is_none() {
            if rtl && !(cb - f.size.width - edge.margin.horizontal() > 0.0 && (edge.auto[1] || edge.auto[3])) {
                f.margin.left = cb - f.size.width - edge.margin.right;
                f.margin.right = edge.margin.right;
            }
            f.margin.left
        } else if rtl {
            (bx1 - f.size.width) - origin.x
        } else {
            bx0 - origin.x
        };
        return (x, f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_steps_past_a_shelf_whose_bottom_does_not_round_trip() {
        // A full-width float that ends at 0.23 in a context whose content box starts at 0.1.
        // In f32, (0.23 - 0.1) + 0.1 is just above 0.23's bottom edge: a walk that converts
        // to local coordinates and back never leaves the shelf (CSS2 units-005 hung on this).
        let origin = Point::new(0.0, 0.1);
        let bottom = 0.23f32;
        assert!((bottom - origin.y) + origin.y < bottom, "the case needs a bottom that does not round-trip");
        let mut floats = FloatContext::default();
        floats.add(Float::Left, Rect::new(0.0, 0.0, 100.0, bottom));
        let mut y = 0.0;
        assert_eq!(floats.fit(origin, &mut y, 10.0, 100.0, 50.0), (0.0, 100.0), "the band below the float is free");
        assert_eq!(y, bottom - origin.y, "the line starts at the float's bottom edge");
        let mut y = 0.0;
        assert_eq!(floats.fit(origin, &mut y, 10.0, 100.0, 0.0), (100.0, 0.0), "what needs no room stays beside the float");
        assert_eq!(y, 0.0);
    }
}
