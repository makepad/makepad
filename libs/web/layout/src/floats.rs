//! Float placement: the exclusion shelves of a block formatting context and
//! the placement of boxes beside them.

use crate::bfc::{box_edges, center_with_auto_margins, clamp, content_size, layout_box, min_max, outer_intrinsic_widths, BoxEdges, Constraint, Ctx, WidthMode, EPS};
use crate::box_tree::{BoxKind, BoxNode};
use crate::paintable::Frag;
use makepad_web_css::{Clear, Float};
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

    /// Left edge and available width relative to the local content box.
    pub(crate) fn band(&self, origin: Point, y: f32, height: f32, width: f32) -> (f32, f32) {
        self.band_at(origin, origin.y + y, height, width)
    }

    /// [`Self::band`] with `y` in the coordinates of the context.
    fn band_at(&self, origin: Point, y: f32, height: f32, width: f32) -> (f32, f32) {
        let (mut left, mut right) = (origin.x, origin.x + width);
        for &(side, r) in &self.shelves {
            if r.y < y + height.max(EPS) && r.bottom() > y {
                if side == Float::Left { left = left.max(r.right()) } else { right = right.min(r.x) }
            }
        }
        (left - origin.x, (right - left).max(0.0))
    }

    /// Find a band that can hold a line or an independent formatting context.
    ///
    /// The walk down the shelves stays in the coordinates of the context: `(bottom -
    /// origin.y) + origin.y` can round to just above `bottom`, and a walk in local
    /// coordinates would then step to the same shelf for ever. Each step here moves to a
    /// lower shelf bottom, so there are at most as many steps as shelves.
    pub(crate) fn fit(&self, origin: Point, y: &mut f32, h: f32, w: f32, need: f32) -> (f32, f32) {
        if !self.shelves.is_empty() { *y = y.max(self.cleared.x.max(self.cleared.y) - origin.y) }
        let mut top = origin.y + *y;
        loop {
            let band = self.band_at(origin, top, h, w);
            let next = self.shelves.iter().map(|(_, r)| r.bottom()).filter(|v| *v > top).min_by(f32::total_cmp);
            match next {
                Some(next) if band.1 < w && band.1 + EPS < need => {
                    top = next;
                    *y = top - origin.y;
                }
                _ => return band,
            }
        }
    }

    pub(crate) fn add(&mut self, side: Float, rect: Rect) {
        self.last_top = rect.y;
        // A row of adjacent floats has one exclusion edge.
        if let Some((s, last)) = self.shelves.last_mut() {
            if *s == side && last.y == rect.y && last.height == rect.height &&
                (last.right() == rect.x || rect.right() == last.x) {
                last.width += rect.width;
                last.x = last.x.min(rect.x);
                return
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
    let w = (f.size.width + f.margin.horizontal()).max(0.0);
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
    let (left, avail) = floats.fit(origin, &mut y, h, width, w);
    let x = if side == Float::Right { left + avail - w } else { left };
    floats.add(side, Rect::new(origin.x + x, origin.y + y, w, h));
    f.pos = Point::new(x + f.margin.left, y + f.margin.top);
    f
}

/// Align an independent box in the exclusion band that spans its height.
pub(crate) fn beside_floats<'a>(
    ctx: &mut Ctx, child: &'a BoxNode<'a>, constraint: Constraint, floats: &FloatContext,
    origin: Point, top: &mut f32, edge: &BoxEdges,
) -> (f32, Frag<'a>) {
    let bs = &child.style.box_style;
    let cb = constraint.cb_width;
    let pb = edge.pb_width();
    let outer = edge.margin.horizontal();
    let (min, max) = min_max(&bs.min_width, &bs.max_width, Some(cb), pb, bs.box_sizing);
    let specified = content_size(&bs.width, Some(cb), pb, bs.box_sizing);
    let (lo, hi) = outer_intrinsic_widths(ctx, child);
    let need = specified.map_or(lo, |w| clamp(w, min, max) + pb + outer);
    let mut height = EPS;
    loop {
        let (left, band) = floats.fit(origin, top, height, cb, need);
        let mut c = constraint;
        if band < cb && specified.is_none() && !matches!(child.kind, BoxKind::Replaced(_)) {
            let mut width = band.max(need);
            if matches!(child.kind, BoxKind::Table) { width = width.min(hi) }
            c.width = WidthMode::Forced(clamp(width - outer - pb, min, max) + pb);
        }
        let mut f = layout_box(ctx, child, &c);
        if f.size.height > height && floats.band(origin, *top, f.size.height, cb) != (left, band) {
            height = f.size.height;
            continue;
        }
        if band < cb && (edge.auto[3] || edge.auto[1]) {
            let mut margins = box_edges(&child.style, cb);
            center_with_auto_margins(&mut margins, band, f.size.width);
            f.margin = margins.margin;
        }
        return (left, f);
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
