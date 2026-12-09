#![forbid(unsafe_code)]
//! The browser's async compositor for one tab: it scrolls the page's last committed display
//! list by itself, on the UI thread, while the page's site thread is busy.
//!
//! A committed frame covers more of the document than the viewport (`overscan_rect`) and says
//! which of its items follow the root scroll (`shift_plan`). A wheel that no page listener may
//! cancel and that no inner scroll container takes moves [`CompositorState::local_scroll`]
//! inside that rectangle at once; the host shifts the shown list there and tells the site with
//! a `SyncScroll` numbered `latest_scroll_seq`. Past the rectangle the list shows the nearest
//! scroll it covers ([`CompositorState::displayed_scroll`]) until the site's next frame. A frame
//! the site commits later says which scroll it took in (`ack_scroll_seq`): an older one is
//! shown shifted toward the compositor's scroll, never back past what is shown; one that took
//! in every scroll is the truth, which is how a page's own `window.scrollTo()` reaches the
//! screen. A wheel left to the page is numbered too (`pending_wheel_seq`): until a frame took
//! it in (`ack_wheel_seq`), the inner scrollers' offsets are stale, so every wheel over one
//! goes to the page.
//!
//! Cost: a wheel is O(nested scroll containers + wheel regions); a commit O(1). Nothing here
//! waits on the site.

use crate::wt;
pub use makepad_web_paint::{shift_display_list_root_scroll, NestedScrollRect, ScrollShiftPlan};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A site's committed frame as the compositor keeps it, in the page's CSS px.
#[derive(Clone, Debug, Default)]
pub struct CompositorFrame {
    pub nav_epoch: u64,
    pub cycle_id: u64,
    pub structure_gen: u64,
    pub ack_scroll_seq: u64,
    pub ack_wheel_seq: u64,
    pub viewport: wt::Size,
    pub dpi: f32,
    pub scroll_offset: wt::Point,
    pub content_size: wt::Size,
    /// The root's smallest scroll: negative on an axis whose overflow grows to the left or up.
    pub min_scroll: wt::Point,
    pub can_shift_scroll: bool,
    pub overscan_rect: wt::Rect,
    pub non_passive_wheel_rects: Vec<wt::Rect>,
    pub nested_scroll_rects: Vec<NestedScrollRect>,
    pub shift_plan: Arc<ScrollShiftPlan>,
    pub display_list: Arc<wt::DisplayList>,
}

impl CompositorFrame {
    /// The root scroll range `(min, max)` of the document: `[0, extent]` on an axis, or
    /// `[-extent, 0]` where its overflow grows to the left or up (right-to-left,
    /// `vertical-rl`, reversed flex).
    pub fn scroll_bounds(&self) -> (wt::Point, wt::Point) {
        let min = self.min_scroll;
        (min, wt::Point::new(min.x + (self.content_size.width - self.viewport.width).max(0.0),
            min.y + (self.content_size.height - self.viewport.height).max(0.0)))
    }

    /// `scroll` held inside [`Self::scroll_bounds`].
    pub fn clamp_scroll(&self, scroll: wt::Point) -> wt::Point {
        let (min, max) = self.scroll_bounds();
        wt::Point::new(scroll.x.clamp(min.x, max.x), scroll.y.clamp(min.y, max.y))
    }

    /// Whether the viewport scrolled to `scroll` lies inside the covered rectangle.
    pub fn covers(&self, scroll: wt::Point) -> bool {
        let r = self.overscan_rect;
        scroll.x >= r.x && scroll.y >= r.y
            && scroll.x + self.viewport.width <= r.right() + 0.5
            && scroll.y + self.viewport.height <= r.bottom() + 0.5
    }

    /// The covered scroll nearest to `scroll`.
    pub fn clamp_covered(&self, scroll: wt::Point) -> wt::Point {
        let r = self.overscan_rect;
        let axis = |v: f32, lo: f32, len: f32, view: f32| v.min(lo + len - view).max(lo);
        wt::Point::new(axis(scroll.x, r.x, r.width, self.viewport.width), axis(scroll.y, r.y, r.height, self.viewport.height))
    }

    /// Whether a viewport at `next` has used up half of the covered rectangle's margin on a
    /// side where the document goes on: the site's rule for building the list again around
    /// the scroll (`scroll_fast::needs_recenter`), so it should get a turn soon.
    fn needs_refill(&self, next: wt::Point) -> bool {
        let (r, view, content, min) = (self.overscan_rect, self.viewport, self.content_size, self.min_scroll);
        let ox = ((r.width - view.width) * 0.5).max(0.0);
        let oy = ((r.height - view.height) * 0.5).max(0.0);
        (next.x - r.x < ox * 0.5 && r.x > min.x + 0.5)
            || (r.right() - (next.x + view.width) < ox * 0.5 && r.right() + 0.5 < min.x + content.width)
            || (next.y - r.y < oy * 0.5 && r.y > min.y + 0.5)
            || (r.bottom() - (next.y + view.height) < oy * 0.5 && r.bottom() + 0.5 < min.y + content.height)
    }
}

/// Why a wheel goes to the page instead of the compositor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollFallbackReason {
    /// No frame has been committed yet.
    NoFrame,
    /// The frame's list needs the page to scroll it (a sticky box in an inner scroller, a
    /// fixed background, a clipped fixed box).
    CannotShift,
    /// A wheel listener may cancel this wheel.
    NonPassiveWheel,
    /// The wheel scrolls an inner scroll container or an iframe, or lands on one while a wheel
    /// the page has not taken in yet may have moved it.
    NestedScroller,
    /// The viewport would leave the covered rectangle: `target` is where the scroll goes,
    /// `clamped` the nearest scroll the shown list covers.
    OutsideOverscan { target: wt::Point, clamped: wt::Point },
}

impl ScrollFallbackReason {
    /// Whether the page has to see the wheel itself (rather than only the new scroll).
    pub fn needs_page_wheel(&self) -> bool {
        !matches!(self, Self::OutsideOverscan { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositorScrollResult {
    /// The compositor scrolled to `target` (CSS px) as `scroll_seq`; `needs_refill` when the
    /// page should build its list around the new scroll soon.
    AsyncShifted { scroll_seq: u64, target: wt::Point, needs_refill: bool },
    FallbackToSite { reason: ScrollFallbackReason },
}

/// What to do with a committed frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FrameInstallAction {
    /// Older than what is shown (an earlier navigation, render cycle or scroll ack).
    Drop,
    /// Behind the compositor's scroll and unable to show it without moving the view back past
    /// what is shown, while the shown frame shows it: the shown one stays until the site has
    /// taken in the newer scroll.
    Defer,
    /// Show it at `scroll` (CSS px): its own scroll, or (`shifted`) the compositor's, or as
    /// near it as the frame covers, between the shown scroll and the compositor's.
    Install { scroll: wt::Point, shifted: bool },
}

/// Display intervals a page frame may be late by before a present goes ahead without it.
const DEADLINE_120HZ: Duration = Duration::from_millis(6);
const DEADLINE_60HZ: Duration = Duration::from_millis(12);

#[derive(Clone, Debug, Default)]
pub struct CompositorState {
    pub committed: Option<CompositorFrame>,
    /// The root scroll the user asked for, in CSS px: where the site goes.
    pub local_scroll: wt::Point,
    /// The root scroll the shown list is at, in CSS px: `local_scroll` once the shown frame
    /// covers it, else the nearest scroll it does. Hit tests of what the user sees use it.
    pub displayed_scroll: wt::Point,
    /// The `scroll_seq` of the newest `SyncScroll`.
    pub latest_scroll_seq: u64,
    /// The `wheel_seq` of the newest wheel left to the page (`SiteCommand::Wheel`).
    pub pending_wheel_seq: u64,
    /// The `RenderOpportunity` not answered yet, and when it went out.
    pub in_flight_cycle: Option<(u64, Instant)>,
    pub last_presented_cycle: u64,
    pub current_nav_epoch: u64,
    pub async_scroll_hits: u64,
    pub fallback_scroll_hits: u64,
    pub commit_count: u64,
    pub last_commit_at: Option<Instant>,
    pub last_commit_interval_ms: f64,
    pub deadline_presents: u64,
}

impl CompositorState {
    /// Where a wheel of `(dx, dy)` at `(x, y)` (CSS px, viewport) takes the root scroll when
    /// the compositor can scroll by itself, and whether the page should refill soon.
    pub fn can_async_scroll(&self, x_css: f32, y_css: f32, dx_css: f32, dy_css: f32) -> Result<(wt::Point, bool), ScrollFallbackReason> {
        let c = self.committed.as_ref().ok_or(ScrollFallbackReason::NoFrame)?;
        if !c.can_shift_scroll {
            return Err(ScrollFallbackReason::CannotShift);
        }
        let inside = |r: &wt::Rect| x_css >= r.x && x_css <= r.right() && y_css >= r.y && y_css <= r.bottom();
        if c.non_passive_wheel_rects.iter().any(inside) {
            return Err(ScrollFallbackReason::NonPassiveWheel);
        }
        // The scrollers where the user sees them; while a wheel the page has not taken in is
        // out, any of them may have moved, so the page decides every wheel over one.
        let (at, shown) = (wt::Point::new(x_css, y_css), self.displayed_scroll);
        let wheel_out = self.pending_wheel_seq > c.ack_wheel_seq;
        if c.nested_scroll_rects.iter().any(|n| if wheel_out { n.hit(at, shown) } else { n.contains_for_wheel(at, shown, dx_css, dy_css) }) {
            return Err(ScrollFallbackReason::NestedScroller);
        }
        let next = c.clamp_scroll(wt::Point::new(self.local_scroll.x + dx_css, self.local_scroll.y + dy_css));
        if !c.covers(next) {
            return Err(ScrollFallbackReason::OutsideOverscan { target: next, clamped: c.clamp_covered(next) });
        }
        Ok((next, c.needs_refill(next)))
    }

    /// [`Self::can_async_scroll`], taken: the compositor's scroll moves (a new `scroll_seq`
    /// when it did) and is shown, or the miss is counted.
    pub fn scroll(&mut self, x_css: f32, y_css: f32, dx_css: f32, dy_css: f32) -> CompositorScrollResult {
        match self.can_async_scroll(x_css, y_css, dx_css, dy_css) {
            Ok((target, needs_refill)) => {
                self.async_scroll_hits += 1;
                self.displayed_scroll = target;
                CompositorScrollResult::AsyncShifted { scroll_seq: self.move_to(target), target, needs_refill }
            }
            Err(reason) => {
                self.fallback_scroll_hits += 1;
                CompositorScrollResult::FallbackToSite { reason }
            }
        }
    }

    /// Takes `target` as the compositor's scroll; the `scroll_seq` its `SyncScroll` carries
    /// (the current one when nothing moved).
    pub fn move_to(&mut self, target: wt::Point) -> u64 {
        if target != self.local_scroll {
            self.local_scroll = target;
            self.latest_scroll_seq += 1;
        }
        self.latest_scroll_seq
    }

    /// Takes in a committed frame. Stale navigations, render cycles and scroll acks are dropped;
    /// a frame that took in every `SyncScroll` sets the scroll; an older one is shown as near
    /// the compositor's scroll as it covers, between the shown scroll and that one, else waits
    /// behind the shown frame, which never moves the view back.
    pub fn on_frame_committed(&mut self, frame: CompositorFrame) -> FrameInstallAction {
        // Every answer retires the render cycle it answers, also one dropped below.
        if self.in_flight_cycle.is_some_and(|(cycle, _)| frame.cycle_id >= cycle) {
            self.in_flight_cycle = None;
        }
        if frame.nav_epoch < self.current_nav_epoch {
            return FrameInstallAction::Drop;
        }
        let new_document = frame.nav_epoch > self.current_nav_epoch || self.committed.is_none();
        if frame.nav_epoch > self.current_nav_epoch {
            self.current_nav_epoch = frame.nav_epoch;
            self.last_presented_cycle = 0;
        }
        let shown_ack = self.committed.as_ref().map_or(0, |c| c.ack_scroll_seq);
        if !new_document && ((frame.cycle_id != 0 && frame.cycle_id < self.last_presented_cycle) || frame.ack_scroll_seq < shown_ack) {
            return FrameInstallAction::Drop;
        }
        self.note_commit(Instant::now());
        let (shown, target) = (self.displayed_scroll, self.local_scroll);
        let toward = frame.clamp_covered(target);
        let between = |p: f32, a: f32, b: f32| p >= a.min(b) - 0.01 && p <= a.max(b) + 0.01;
        let action = if new_document || frame.ack_scroll_seq >= self.latest_scroll_seq {
            self.local_scroll = frame.scroll_offset;
            FrameInstallAction::Install { scroll: frame.scroll_offset, shifted: false }
        } else if frame.can_shift_scroll && between(toward.x, shown.x, target.x) && between(toward.y, shown.y, target.y) {
            // At the compositor's scroll when the frame covers it, else as near as it goes.
            FrameInstallAction::Install { scroll: toward, shifted: true }
        } else if self.committed.as_ref().is_some_and(|c| c.can_shift_scroll && c.covers(shown)) {
            return FrameInstallAction::Defer;
        } else if frame.can_shift_scroll {
            FrameInstallAction::Install { scroll: toward, shifted: true }
        } else {
            FrameInstallAction::Install { scroll: frame.scroll_offset, shifted: false }
        };
        if let FrameInstallAction::Install { scroll, .. } = action {
            self.displayed_scroll = scroll;
        }
        self.last_presented_cycle = self.last_presented_cycle.max(frame.cycle_id);
        self.committed = Some(frame);
        action
    }

    /// Takes the site's answer to a render opportunity that brought no frame: the cycle is
    /// over once the answer is for it (or a later one) and not from an earlier document.
    pub fn on_render_ack(&mut self, nav_epoch: u64, cycle_id: u64) {
        if nav_epoch >= self.current_nav_epoch && self.in_flight_cycle.is_some_and(|(cycle, _)| cycle_id >= cycle) {
            self.in_flight_cycle = None;
        }
    }

    fn note_commit(&mut self, now: Instant) {
        self.commit_count += 1;
        if let Some(at) = self.last_commit_at {
            self.last_commit_interval_ms = now.saturating_duration_since(at).as_secs_f64() * 1000.0;
        }
        self.last_commit_at = Some(now);
    }

    /// The page's commit rate: 0 once it has committed nothing for a second (or twice its
    /// last interval), so an idle or blocked page never shows its last busy rate.
    pub fn commit_hz(&self, now: Instant) -> f64 {
        let ms = self.last_commit_interval_ms;
        match self.last_commit_at {
            Some(at) if ms > 0.0 && now.saturating_duration_since(at).as_secs_f64() * 1000.0 <= (2.0 * ms).max(1000.0) => 1000.0 / ms,
            _ => 0.0,
        }
    }

    /// Forgets the shown frame (the page cleared its document); counters and fences stay.
    pub fn clear_committed(&mut self) {
        self.committed = None;
    }

    /// Whether the in-flight render cycle is past this display's deadline (6 ms at 120 Hz,
    /// 12 ms at 60 Hz): the present goes ahead with the frame already installed.
    pub fn should_deadline_present(&self, now: Instant, vsync_hz_120: bool) -> bool {
        let budget = if vsync_hz_120 { DEADLINE_120HZ } else { DEADLINE_60HZ };
        self.in_flight_cycle.is_some_and(|(_, at)| now.saturating_duration_since(at) >= budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(nav_epoch: u64, cycle_id: u64, ack: u64, scroll_y: f32) -> CompositorFrame {
        CompositorFrame {
            nav_epoch, cycle_id, ack_scroll_seq: ack, viewport: wt::Size::new(400.0, 300.0),
            scroll_offset: wt::Point::new(0.0, scroll_y), content_size: wt::Size::new(400.0, 6000.0),
            can_shift_scroll: true, overscan_rect: wt::Rect::new(-128.0, scroll_y - 384.0, 656.0, 1068.0),
            ..Default::default()
        }
    }

    #[test]
    fn compositor_scroll_fences_and_wheel_routing() {
        let mut c = CompositorState::default();
        assert_eq!(c.scroll(10.0, 10.0, 0.0, 40.0), CompositorScrollResult::FallbackToSite { reason: ScrollFallbackReason::NoFrame });
        assert_eq!(c.on_frame_committed(frame(1, 0, 0, 1000.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1000.0), shifted: false });
        // Inside the covered rectangle the compositor scrolls by itself, numbering each move.
        let r = c.scroll(10.0, 10.0, 0.0, 40.0);
        assert_eq!(r, CompositorScrollResult::AsyncShifted { scroll_seq: 1, target: wt::Point::new(0.0, 1040.0), needs_refill: false });
        assert_eq!(c.scroll(10.0, 10.0, 0.0, 160.0), CompositorScrollResult::AsyncShifted {
            scroll_seq: 2, target: wt::Point::new(0.0, 1200.0), needs_refill: true }, "past half the margin below");
        let Err(ScrollFallbackReason::OutsideOverscan { target, clamped }) = c.can_async_scroll(10.0, 10.0, 0.0, 400.0) else { panic!() };
        assert_eq!((target.y, clamped.y), (1600.0, 1384.0), "the nearest covered scroll is the window's last");
        // A late frame against scroll 1 is shown at the compositor's scroll; a stale one is dropped.
        assert_eq!(c.on_frame_committed(frame(1, 0, 1, 1040.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1200.0), shifted: true });
        assert_eq!(c.on_frame_committed(frame(1, 0, 0, 1000.0)), FrameInstallAction::Drop, "an older ack than the shown one");
        assert_eq!(c.on_frame_committed(frame(1, 0, 2, 1150.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 1150.0), shifted: false },
            "a frame that took in every scroll sets it (window.scrollTo)");
        assert_eq!(c.local_scroll.y, 1150.0);
        // A frame behind the compositor that cannot cover it waits behind the shown one.
        c.move_to(wt::Point::new(0.0, 1300.0));
        assert_eq!(c.on_frame_committed(frame(1, 0, 2, 2000.0)), FrameInstallAction::Defer);
        // Wheel listeners and inner scrollers that can still move take the wheel.
        let mut f = frame(2, 0, 3, 0.0);
        f.nested_scroll_rects.push(NestedScrollRect { rect: wt::Rect::new(0.0, 100.0, 200.0, 100.0), max_scroll: wt::Point::new(0.0, 50.0), ..Default::default() });
        assert!(matches!(c.on_frame_committed(f.clone()), FrameInstallAction::Install { shifted: false, .. }), "a new document starts afresh");
        assert_eq!(c.can_async_scroll(10.0, 150.0, 0.0, 10.0), Err(ScrollFallbackReason::NestedScroller));
        assert_eq!(c.can_async_scroll(10.0, 150.0, 0.0, -10.0), Ok((wt::Point::ZERO, false)), "a scroller at its top passes the wheel on");
        assert!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0).is_ok(), "beside the scroller the root scrolls");
        f.non_passive_wheel_rects.push(wt::Rect::new(0.0, 0.0, 400.0, 300.0));
        f.nav_epoch = 3;
        c.on_frame_committed(f);
        assert_eq!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0), Err(ScrollFallbackReason::NonPassiveWheel));
        assert_eq!(c.on_frame_committed(frame(2, 0, 9, 0.0)), FrameInstallAction::Drop, "an earlier navigation is fenced");
        // Render cycles: an answer retires the cycle; an overdue one lets the present go on.
        let sent = Instant::now() - Duration::from_millis(8);
        c.in_flight_cycle = Some((4, sent));
        assert!(c.should_deadline_present(Instant::now(), true) && !c.should_deadline_present(Instant::now(), false));
        c.on_frame_committed(frame(3, 4, 9, 0.0));
        assert_eq!((c.in_flight_cycle, c.last_presented_cycle), (None, 4));
        assert_eq!(c.on_frame_committed(frame(3, 3, 9, 0.0)), FrameInstallAction::Drop, "an older render cycle than the shown one");
        let at = c.last_commit_at.expect("commits were timed");
        c.last_commit_interval_ms = 16.0;
        assert_eq!((c.commit_hz(at), c.commit_hz(at + Duration::from_secs(2))), (62.5, 0.0), "an idle page shows 0 Hz");
    }

    /// Past the covered rectangle the list shows the nearest scroll it covers: hit tests use
    /// that, and a late frame never moves the view back past it. A wheel left to the page
    /// fences the inner scrollers; negative scroll ranges are kept; render acks end a cycle.
    #[test]
    fn compositor_displayed_scroll_wheel_fence_and_signed_bounds() {
        let mut c = CompositorState::default();
        let mut f = frame(1, 0, 0, 0.0);
        f.nested_scroll_rects.push(NestedScrollRect { rect: wt::Rect::new(0.0, 400.0, 200.0, 100.0), max_scroll: wt::Point::new(0.0, 50.0), ..Default::default() });
        c.on_frame_committed(f.clone());
        // A scrollbar drag to 1000: the list shows 384, the most it covers, the site goes to 1000.
        (c.local_scroll, c.latest_scroll_seq, c.displayed_scroll) = (wt::Point::new(0.0, 1000.0), 1, wt::Point::new(0.0, 384.0));
        assert_eq!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0), Err(ScrollFallbackReason::NestedScroller), "the scroller is where the user sees it");
        let mut stale = f.clone();
        stale.can_shift_scroll = false;
        assert_eq!(c.on_frame_committed(stale), FrameInstallAction::Defer, "a stale frame at 0 never snaps back from 384");
        assert_eq!(c.on_frame_committed(frame(1, 0, 0, 500.0)), FrameInstallAction::Install { scroll: wt::Point::new(0.0, 884.0), shifted: true },
            "a frame covering part of the way shows as near the target as it goes");
        assert_eq!((c.displayed_scroll.y, c.local_scroll.y), (884.0, 1000.0));
        // A wheel the page has not taken in may have moved the scroller: the page decides.
        f.ack_scroll_seq = 1;
        c.on_frame_committed(f.clone());
        assert!(c.can_async_scroll(10.0, 450.0, 0.0, -10.0).is_ok(), "the scroller at its top passes an upward wheel on");
        c.pending_wheel_seq = 1;
        assert_eq!(c.can_async_scroll(10.0, 450.0, 0.0, -10.0), Err(ScrollFallbackReason::NestedScroller), "a wheel is out");
        assert!(c.can_async_scroll(10.0, 50.0, 0.0, 10.0).is_ok(), "off the scroller the compositor still scrolls");
        f.ack_wheel_seq = 1;
        c.on_frame_committed(f);
        assert!(c.can_async_scroll(10.0, 450.0, 0.0, -10.0).is_ok(), "the page took the wheel in");
        // Right-to-left: the root scrolls over [-600, 0] across.
        let mut rtl = frame(2, 0, 9, 0.0);
        (rtl.content_size.width, rtl.min_scroll) = (1000.0, wt::Point::new(-600.0, 0.0));
        c.on_frame_committed(rtl);
        assert_eq!(c.committed.as_ref().unwrap().scroll_bounds(), (wt::Point::new(-600.0, 0.0), wt::Point::new(0.0, 5700.0)));
        assert_eq!(c.can_async_scroll(10.0, 50.0, -50.0, 0.0).map(|(to, _)| to.x), Ok(-50.0), "a leftward wheel from 0 scrolls");
        assert_eq!(c.can_async_scroll(10.0, 50.0, 50.0, 0.0).map(|(to, _)| to.x), Ok(0.0), "0 is the right end");
        // A render cycle is over with its own ack (or a later one), never an earlier document's.
        c.in_flight_cycle = Some((5, Instant::now()));
        c.on_render_ack(2, 4);
        c.on_render_ack(1, 5);
        assert!(c.in_flight_cycle.is_some(), "an earlier cycle's or document's ack");
        c.on_render_ack(2, 5);
        assert_eq!(c.in_flight_cycle, None);
    }
}
