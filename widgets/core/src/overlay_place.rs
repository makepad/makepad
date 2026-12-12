//! One placement rule for every anchored popup.
//!
//! Why: four widgets grew four private copies of "hang it off the anchor,
//! flip to the other side when it does not fit, pull it back inboard" —
//! DropToggles, DropSlider, ComboBox and DropDown2 each spelled the same
//! arithmetic their own way, and the popover, tooltip and menu work needs
//! a fifth, sixth and seventh copy. This module is that arithmetic once.
//! It is pure: layout points in, layout points out, no `Cx`, so it runs on
//! the event side (where there is no `Cx2d` to lay anything out in) and
//! every rule has a unit test.
//!
//! The rule, in order:
//! 1. `match_anchor_width` widens the popup to the anchor; it never narrows.
//! 2. An axis whose bounds extent is zero or negative is UNBOUNDED: no flip,
//!    no shift, no clamp on it. That is how a site says "I do not know the
//!    pass yet" (the first event after opening) or "I never flipped and do
//!    not want to start now" — without an `Option` in the request.
//! 3. Main axis (the side's own): keep the requested side when the popup
//!    fits there; else take the opposite side when it fits there; else take
//!    the roomier side, ties going to the requested one. Then shrink the
//!    popup to the room on the chosen side, AWAY from the anchor: the
//!    anchor-facing edge stays put, only the far edge moves.
//! 4. Cross axis: start from the alignment, shrink to the bounds, then pull
//!    inboard with the low edge winning when the popup is still too big.
//! 5. `arrow_at` is where a pointer would sit: on the popup edge that faces
//!    the anchor, under the anchor's centre, clamped to that edge.
//! 6. [`pointer_on_edge`] turns that point into the pointer a popup draws as
//!    part of its own outline, kept off the rounded corners, and
//!    [`slide_for_pointer`] first moves a popup off an anchor too small for
//!    that pointer to reach its middle otherwise.
//!
//! Nothing here panics: the clamps are `max`/`min` pairs, so a request with
//! a negative size or an inside-out rect gives a degenerate answer, not a
//! crash on the event thread.

use crate::makepad_draw::*;

use crate::makepad_draw::{dvec2, DVec2, Rect};

/** Which edge of the anchor the popup hangs off. */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

impl Side {
    /** The side across the anchor: where a flip lands. */
    pub fn opposite(self) -> Side {
        match self {
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }

    /** True for Top and Bottom: the popup hangs along y and aligns along x. */
    pub fn is_vertical(self) -> bool {
        matches!(self, Side::Top | Side::Bottom)
    }
}

/** How the popup lines up with the anchor along the cross axis. Named
`PlaceAlign` because the turtle's `Align` is glob-exported into every widget
file and a second `Align` would make each of those uses ambiguous. */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceAlign {
    /** The popup's low edge on the anchor's low edge (left edges, or top edges). */
    Start,
    /** The popup centred on the anchor. */
    Center,
    /** The popup's high edge on the anchor's high edge (right edges, or bottom edges). */
    End,
}

/// Which event last had its Escape claimed by an overlay.
#[derive(Default)]
struct EscapeClaim {
    event_id: u64,
}

/// Claim this Escape for one overlay, and answer whether the claim was
/// won.
///
/// Overlays cannot decide this from the lock stack. They are dispatched in
/// tree order, not innermost-first, and the first one to act releases its
/// lock as it closes; the next one down then looks, sees nothing above it
/// and closes too, so one press unwinds the whole stack. A claim keyed to
/// the event settles it: the first overlay to ask gets the press and every
/// other one leaves it alone until the next.
///
/// The dispatch order decides who asks first, so an overlay should still
/// check that nothing is locked above it before asking — the claim stops
/// the second closer, and the lock check stops the wrong one from being
/// first.
pub fn claim_escape(cx: &mut Cx) -> bool {
    let event_id = cx.event_id();
    let claim = cx.global::<EscapeClaim>();
    if claim.event_id == event_id {
        return false;
    }
    claim.event_id = event_id;
    true
}

thread_local! {
    /// Sweep locks whose owners were dropped still holding them. A widget is
    /// dropped where no `Cx` is at hand to release anything, so the areas
    /// wait here for the next event.
    static ORPHANED_LOCKS: std::cell::RefCell<Vec<Area>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Leave sweep locks for the next event to release, from a `Drop` that has
/// no `Cx`. An overlay dropped while it held the pointer (its page rebuilt
/// on a theme or story switch while it was open) would otherwise turn away
/// every hit test in the window for good.
pub(crate) fn orphan_sweep_locks(areas: &[Area]) {
    let _ = ORPHANED_LOCKS.try_with(|orphans| orphans.borrow_mut().extend_from_slice(areas));
}

/// Release every lock a dropped overlay left behind: the ones it handed
/// over from its `Drop`, and the ones held by an owner that had no `Drop` to
/// hand them over with (see [`release_stale_sweep_locks`]). The window does
/// this as each event reaches it, so a tree left with no overlay of the kind
/// that was dropped still gets its input back; an overlay does it too before
/// taking a lock of its own, for a tree with no window above it.
/// Forget the last Escape claim and every orphaned lock: a pooled test
/// context is handed to case after case without an event loop, so its
/// event id never moves and the first case's claim would refuse every
/// later case's Escape.
pub(crate) fn reset_for_test(cx: &mut Cx) {
    // `set_global` keeps an existing global; this one must be replaced.
    *cx.global::<EscapeClaim>() = EscapeClaim::default();
    let _ = ORPHANED_LOCKS.try_with(|orphans| orphans.borrow_mut().clear());
}
pub(crate) fn release_orphaned_sweep_locks(cx: &mut Cx) {
    let orphans = ORPHANED_LOCKS
        .try_with(|orphans| std::mem::take(&mut *orphans.borrow_mut()))
        .unwrap_or_default();
    for area in orphans {
        cx.sweep_unlock(area);
    }
    release_stale_sweep_locks(cx);
}

/// Let go of every lock whose area names nothing drawn any more: its draw
/// list was dropped along with the page it belonged to, or has been drawn
/// again without the owner drawing into it, or it sits in an overlay the last
/// frame left out, like a modal on a hidden page. An owner that is still drawn
/// never reads as gone, because each draw moves the lock to the fresh handle
/// together with the owner's own area.
///
/// Why here and not only in each overlay's `Drop`: most widgets that take
/// the lock have no `Drop`, and one dropped open (its page rebuilt on a story
/// or theme switch) turned away every press in the window until the app was
/// restarted. This catches all of them, once the list is drawn again or
/// freed; a `Drop` that orphans its lock only lets go a frame sooner.
///
/// The stack is taken apart and the living owners put back in their order,
/// so a stale lock under a living one goes too and the nesting is kept.
fn release_stale_sweep_locks(cx: &mut Cx) {
    if cx.sweep_lock_area().is_none() {
        return;
    }
    let mut held = Vec::new();
    while let Some(top) = cx.sweep_lock_area() {
        held.push(top);
        cx.sweep_unlock(top);
    }
    for area in held.into_iter().rev() {
        if !names_nothing_drawn(cx, area) {
            cx.sweep_lock(area);
        }
    }
}

/// True when an area's draw list has been freed, or drawn again since the
/// area was handed out, or the area is in an overlay the last frame left out.
/// An empty area names no list, so it is never judged here.
pub(crate) fn names_nothing_drawn(cx: &Cx, area: Area) -> bool {
    let Some(mut list) = area.draw_list_id() else {
        return false;
    };
    if cx.draw_lists.is_id_freed(list) || !area.is_valid(cx) {
        return true;
    }
    // An overlay whose parent list was drawn again without it is off screen, like a hidden page's
    // modal. Only overlays get a depth floor, so that's how we tell them from plain lists.
    while let Some(drawn) = cx.draw_lists.checked_index(list) {
        let Some(parent) = drawn.codeflow_parent_id else {
            break;
        };
        if drawn.overlay_z_lift > 0.0
            && cx.draw_lists.checked_index(parent).is_some_and(|parent| parent.redraw_id != drawn.redraw_id)
        {
            return true;
        }
        list = parent;
    }
    false
}

/** A side and an alignment: one of the twelve places a popup can hang. */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub side: Side,
    pub align: PlaceAlign,
}

impl Placement {
    pub const fn new(side: Side, align: PlaceAlign) -> Placement {
        Placement { side, align }
    }

    pub const TOP_START: Placement = Placement::new(Side::Top, PlaceAlign::Start);
    pub const TOP_CENTER: Placement = Placement::new(Side::Top, PlaceAlign::Center);
    pub const TOP_END: Placement = Placement::new(Side::Top, PlaceAlign::End);
    pub const BOTTOM_START: Placement = Placement::new(Side::Bottom, PlaceAlign::Start);
    pub const BOTTOM_CENTER: Placement = Placement::new(Side::Bottom, PlaceAlign::Center);
    pub const BOTTOM_END: Placement = Placement::new(Side::Bottom, PlaceAlign::End);
    pub const LEFT_START: Placement = Placement::new(Side::Left, PlaceAlign::Start);
    pub const LEFT_CENTER: Placement = Placement::new(Side::Left, PlaceAlign::Center);
    pub const LEFT_END: Placement = Placement::new(Side::Left, PlaceAlign::End);
    pub const RIGHT_START: Placement = Placement::new(Side::Right, PlaceAlign::Start);
    pub const RIGHT_CENTER: Placement = Placement::new(Side::Right, PlaceAlign::Center);
    pub const RIGHT_END: Placement = Placement::new(Side::Right, PlaceAlign::End);
}

/** Everything `place` needs, all in one coordinate space (window-absolute
layout points at every current site). */
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaceRequest {
    /** The rect the popup hangs off. */
    pub anchor: Rect,
    /** The popup's wanted size, before any widening to the anchor or
    shrinking to the bounds. */
    pub size: DVec2,
    /** Where the popup may go. An axis whose extent is zero or negative is
    unbounded on that axis: no flip, no shift, no shrink there. */
    pub bounds: Rect,
    /** Distance between the anchor's edge and the popup's facing edge. */
    pub gap: f64,
    /** The wanted side and alignment; `Placed::side` says which side was
    actually taken. */
    pub placement: Placement,
    /** Widen the popup to the anchor's width when it is narrower; it is
    never narrowed. Pass a zero width to get exactly the anchor's. This is
    the `max(content, trigger)` rule both list popups use. */
    pub match_anchor_width: bool,
}

/** What `place` decided. */
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    /** Where the popup goes, after the flip, the shift and the shrink. */
    pub rect: Rect,
    /** The side taken; differs from the request's when it flipped. */
    pub side: Side,
    /** The point on the popup's anchor-facing edge under the anchor's
    centre, clamped to that edge, for a pointer or arrow to sit at. */
    pub arrow_at: DVec2,
}

/// Pull a span of `extent` back inside `[lo, lo + room]`: the start is
/// clamped so the span ends before `lo + room`, and when the span is longer
/// than the room the low edge wins. A `room` of zero or less means
/// unbounded and returns `start` untouched. Never panics.
pub fn span_inboard(start: f64, extent: f64, lo: f64, room: f64) -> f64 {
    if room > 0.0 {
        start.max(lo).min((lo + room - extent).max(lo))
    } else {
        start
    }
}

/// Decide where a popup of `req.size` hangs off `req.anchor`: flip when it
/// does not fit, shift it inboard, shrink it to the room. See the module
/// doc for the rule.
pub fn place_overlay(req: &PlaceRequest) -> Placed {
    let anchor = req.anchor;
    let bounds = req.bounds;
    let gap = req.gap;
    let mut size = req.size;
    if req.match_anchor_width {
        size.x = size.x.max(anchor.size.x);
    }
    let requested = req.placement.side;
    let vertical = requested.is_vertical();

    // Main axis: the side's own. Room is the distance from the anchor's
    // edge plus the gap to the bounds' edge on that side, NOT floored, so
    // "does not fit" and "roomier" both read straight off it.
    let room = |side: Side| -> f64 {
        match side {
            Side::Bottom => (bounds.pos.y + bounds.size.y) - (anchor.pos.y + anchor.size.y + gap),
            Side::Top => (anchor.pos.y - gap) - bounds.pos.y,
            Side::Right => (bounds.pos.x + bounds.size.x) - (anchor.pos.x + anchor.size.x + gap),
            Side::Left => (anchor.pos.x - gap) - bounds.pos.x,
        }
    };
    let (main_extent, main_bound) = if vertical {
        (size.y, bounds.size.y)
    } else {
        (size.x, bounds.size.x)
    };
    let (side, main_extent) = if main_bound > 0.0 {
        let opposite = requested.opposite();
        let side = if main_extent <= room(requested) {
            requested
        } else if main_extent <= room(opposite) {
            opposite
        } else if room(opposite) > room(requested) {
            opposite
        } else {
            requested
        };
        (side, main_extent.min(room(side).max(0.0)))
    } else {
        (requested, main_extent)
    };

    // Cross axis: align, shrink to the bounds, pull inboard.
    let (anchor_start, anchor_extent, cross_extent, bounds_start, bounds_extent) = if vertical {
        (anchor.pos.x, anchor.size.x, size.x, bounds.pos.x, bounds.size.x)
    } else {
        (anchor.pos.y, anchor.size.y, size.y, bounds.pos.y, bounds.size.y)
    };
    let cross_extent = if bounds_extent > 0.0 {
        cross_extent.min(bounds_extent)
    } else {
        cross_extent
    };
    let cross_start = match req.placement.align {
        PlaceAlign::Start => anchor_start,
        PlaceAlign::Center => anchor_start + (anchor_extent - cross_extent) * 0.5,
        PlaceAlign::End => anchor_start + anchor_extent - cross_extent,
    };
    let cross_start = span_inboard(cross_start, cross_extent, bounds_start, bounds_extent);

    let rect = match side {
        Side::Bottom => Rect {
            pos: dvec2(cross_start, anchor.pos.y + anchor.size.y + gap),
            size: dvec2(cross_extent, main_extent),
        },
        Side::Top => Rect {
            pos: dvec2(cross_start, anchor.pos.y - gap - main_extent),
            size: dvec2(cross_extent, main_extent),
        },
        Side::Right => Rect {
            pos: dvec2(anchor.pos.x + anchor.size.x + gap, cross_start),
            size: dvec2(main_extent, cross_extent),
        },
        Side::Left => Rect {
            pos: dvec2(anchor.pos.x - gap - main_extent, cross_start),
            size: dvec2(main_extent, cross_extent),
        },
    };

    let centre = anchor.center();
    let along_x = centre.x.max(rect.pos.x).min(rect.pos.x + rect.size.x);
    let along_y = centre.y.max(rect.pos.y).min(rect.pos.y + rect.size.y);
    let arrow_at = match side {
        Side::Bottom => dvec2(along_x, rect.pos.y),
        Side::Top => dvec2(along_x, rect.pos.y + rect.size.y),
        Side::Right => dvec2(rect.pos.x, along_y),
        Side::Left => dvec2(rect.pos.x + rect.size.x, along_y),
    };

    Placed {
        rect,
        side,
        arrow_at,
    }
}

/** A pointer drawn as part of a popup's own outline, in the popup's local
space: the popup's top-left corner is the origin. */
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointer {
    /** The middle of the pointer's base, on the popup's outline. */
    pub base: DVec2,
    /** The point, out from the base toward the anchor. */
    pub tip: DVec2,
}

/// Put a pointer on the edge of a popup of `size` that faces its anchor.
///
/// `side` is the side of the anchor the popup was placed on
/// ([`Placed::side`]), so the pointer is on the popup's opposite edge,
/// aiming back. `at` is the point to aim at in the popup's local space —
/// [`Placed::arrow_at`] less the placed rect's position — and only its
/// coordinate along the edge is read, so the pointer slides along the edge
/// to follow an anchor the popup was shifted away from. `length` is how far
/// the point stands out; the base is twice that. `outline` is how far inside
/// the popup's rect its outline runs, which is where the base goes. `corner`
/// is how far a rounded corner reaches along the edge from each end: the
/// whole base stays on the straight part between them, because a base that
/// straddles a corner leaves a notch where the curve falls away under it.
/// An edge too short for that holds the pointer at its middle.
pub fn pointer_on_edge(side: Side, size: DVec2, at: DVec2, length: f64, outline: f64, corner: f64) -> Pointer {
    let length = length.max(0.0);
    let along = |v: f64, extent: f64| -> f64 {
        let lo = corner + length;
        let hi = extent - corner - length;
        if hi < lo {
            extent * 0.5
        } else {
            v.max(lo).min(hi)
        }
    };
    match side {
        // The popup is below the anchor: the pointer is on its top edge.
        Side::Bottom => {
            let x = along(at.x, size.x);
            Pointer {
                base: dvec2(x, outline),
                tip: dvec2(x, outline - length),
            }
        }
        Side::Top => {
            let x = along(at.x, size.x);
            Pointer {
                base: dvec2(x, size.y - outline),
                tip: dvec2(x, size.y - outline + length),
            }
        }
        // The popup is right of the anchor: the pointer is on its left edge.
        Side::Right => {
            let y = along(at.y, size.y);
            Pointer {
                base: dvec2(outline, y),
                tip: dvec2(outline - length, y),
            }
        }
        Side::Left => {
            let y = along(at.y, size.y);
            Pointer {
                base: dvec2(size.x - outline, y),
                tip: dvec2(size.x - outline + length, y),
            }
        }
    }
}

/// Slide a placed popup along the edge that faces its anchor, just far
/// enough that a pointer kept `keep` in from each end of that edge (the
/// `corner` plus the `length` given to [`pointer_on_edge`]) lands on the
/// anchor's middle.
///
/// Only an anchor shorter than twice `keep` along that edge moves the popup,
/// down to the one-point anchor a press at the pointer gives. Lined up with
/// such an anchor's start or end, the popup puts the anchor's middle on the
/// stretch of edge a pointer may not take, and the pointer would stop past
/// that middle, or past the anchor altogether. A longer anchor leaves the
/// popup where the placement put it: its middle is already within reach,
/// or, when the anchor is longer than the popup, the slide it would take is
/// as long as the anchor and would undo the alignment that was asked for,
/// so the pointer takes the nearest end of the straight part, which is
/// still over the anchor.
///
/// The slide stops at `bounds` and never pulls back a popup that is already
/// past them; an axis with no extent is unbounded, as it is for
/// [`place_overlay`]. `arrow_at` moves with the popup.
pub fn slide_for_pointer(placed: Placed, anchor: Rect, bounds: Rect, keep: f64) -> Placed {
    let vertical = placed.side.is_vertical();
    let along = |v: DVec2| if vertical { v.x } else { v.y };
    if along(anchor.size) >= keep * 2.0 {
        return placed;
    }
    let (start, extent) = (along(placed.rect.pos), along(placed.rect.size));
    let centre = along(anchor.center());
    // Where on the edge the pointer can take the anchor's middle, by the
    // rule `pointer_on_edge` places it with: the nearest point of the
    // straight part, or the middle of an edge too short to have one.
    let reach = if extent < keep * 2.0 {
        extent * 0.5
    } else {
        (centre - start).max(keep).min(extent - keep)
    };
    let wanted = centre - reach;
    let (lo, room) = (along(bounds.pos), along(bounds.size));
    let moved = if room <= 0.0 {
        wanted
    } else if wanted < start {
        wanted.max(start.min(lo))
    } else {
        wanted.min(start.max(lo + room - extent))
    };
    let mut rect = placed.rect;
    let mut arrow_at = placed.arrow_at;
    let point = centre.max(moved).min(moved + extent);
    if vertical {
        rect.pos.x = moved;
        arrow_at.x = point;
    } else {
        rect.pos.y = moved;
        arrow_at.y = point;
    }
    Placed { rect, side: placed.side, arrow_at }
}

#[cfg(test)]
#[path = "overlay_place_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "overlay_place_lock_tests.rs"]
mod lock_tests;
