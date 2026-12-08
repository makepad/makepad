//! Wheel and trackpad scrolls gathered into one page scroll per display frame.
//!
//! A 120 Hz trackpad delivers several scroll events between two frames; each
//! used to scroll, lay out and paint the page. [`WheelCoalescer`] sums them and
//! hands the page one wheel a frame, and tracks the trackpad gesture around
//! them so the page defers `:hover` until the fingers lift and the coast ends.
//! A discrete mouse wheel never opens a gesture: its clicks update hover on
//! the frame they land in.
#![forbid(unsafe_code)]

use makepad_web_renderer::SurfaceScrollPhase;

/// The scrolling gathered since the last flush, at the pointer's latest place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PendingWheel {
    pub x: f32,
    pub y: f32,
    pub dx: f32,
    pub dy: f32,
}

/// What a flush hands the page, in this order: the gesture's start, the
/// wheel, the gesture's end (`Some(true)` starts it, `Some(false)` ends it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CoalescedFlush {
    pub wheel: Option<PendingWheel>,
    pub gesture_transition: Option<bool>,
}

#[derive(Default, Debug)]
pub(crate) struct WheelCoalescer {
    pending: Option<PendingWheel>,
    /// The trackpad says a gesture (or its coast) is under way.
    gesture_active: bool,
    /// The gesture ended; the next flush ends it unless the coast takes over first.
    pending_gesture_end: bool,
    /// What the page was last told.
    runtime_gesture_active: bool,
}

impl WheelCoalescer {
    /// Takes one wheel event. Returns whether a flush is due at the next frame.
    pub(crate) fn push(&mut self, x: f32, y: f32, dx: f32, dy: f32, phase: SurfaceScrollPhase, is_mouse: bool) -> bool {
        if dx != 0.0 || dy != 0.0 {
            let wheel = self.pending.get_or_insert(PendingWheel { x, y, dx: 0.0, dy: 0.0 });
            (wheel.x, wheel.y) = (x, y);
            wheel.dx += dx;
            wheel.dy += dy;
        }
        if !is_mouse {
            match phase {
                SurfaceScrollPhase::Began | SurfaceScrollPhase::Changed | SurfaceScrollPhase::Momentum => {
                    self.gesture_active = true;
                    self.pending_gesture_end = false;
                }
                SurfaceScrollPhase::Ended | SurfaceScrollPhase::MomentumEnded => self.pending_gesture_end = true,
                // A finger caught the coast: the gesture ends, with no scroll of its own.
                SurfaceScrollPhase::Touched => {
                    if !(self.gesture_active || self.runtime_gesture_active) {
                        return false;
                    }
                    self.pending_gesture_end = true;
                    return true;
                }
                SurfaceScrollPhase::None => {}
            }
        }
        self.has_pending()
    }

    /// Whether the next frame has something to hand the page.
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
            || self.gesture_active != self.runtime_gesture_active
            || (self.pending_gesture_end && self.runtime_gesture_active)
    }

    /// The flush at a display frame.
    pub(crate) fn take_flush(&mut self) -> Option<CoalescedFlush> {
        let gesture_transition = if self.pending_gesture_end {
            // A gesture that began and ended within one frame tells the page nothing.
            (self.pending_gesture_end, self.gesture_active) = (false, false);
            std::mem::take(&mut self.runtime_gesture_active).then_some(false)
        } else if self.gesture_active && !self.runtime_gesture_active {
            self.runtime_gesture_active = true;
            Some(true)
        } else {
            None
        };
        Self::flush(self.pending.take(), gesture_transition)
    }

    /// The flush ahead of input that must not land mid-gesture (a press, a
    /// pointer move, a tab switch, a navigation): the scroll so far, and the
    /// gesture's end.
    pub(crate) fn cancel_gesture(&mut self) -> Option<CoalescedFlush> {
        (self.gesture_active, self.pending_gesture_end) = (false, false);
        let gesture_transition = std::mem::take(&mut self.runtime_gesture_active).then_some(false);
        Self::flush(self.pending.take(), gesture_transition)
    }

    fn flush(wheel: Option<PendingWheel>, gesture_transition: Option<bool>) -> Option<CoalescedFlush> {
        (wheel.is_some() || gesture_transition.is_some()).then_some(CoalescedFlush { wheel, gesture_transition })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SurfaceScrollPhase as P;

    fn trackpad(c: &mut WheelCoalescer, dy: f32, phase: SurfaceScrollPhase) -> bool {
        c.push(10.0, 20.0 + dy, 0.0, dy, phase, false)
    }

    #[test]
    fn coalesces_multiple_trackpad_events_into_single_vsync_delta() {
        let mut c = WheelCoalescer::default();
        assert!(trackpad(&mut c, 3.0, P::Began) && trackpad(&mut c, 4.0, P::Changed) && trackpad(&mut c, 5.0, P::Changed));
        let flush = c.take_flush().expect("a flush");
        assert_eq!(flush.wheel, Some(PendingWheel { x: 10.0, y: 25.0, dx: 0.0, dy: 12.0 }), "one summed wheel at the latest place");
        assert_eq!(flush.gesture_transition, Some(true), "the page hears the gesture start");
        assert!(!c.has_pending() && c.take_flush().is_none(), "nothing more until the next event");
        trackpad(&mut c, 2.0, P::Changed);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None), "the gesture starts once");
    }

    #[test]
    fn ended_then_momentum_does_not_flush_premature_gesture_end() {
        let mut c = WheelCoalescer::default();
        trackpad(&mut c, 4.0, P::Changed);
        assert_eq!(c.take_flush().and_then(|f| f.gesture_transition), Some(true));
        trackpad(&mut c, 1.0, P::Ended);
        trackpad(&mut c, 6.0, P::Momentum);
        let flush = c.take_flush().expect("the coast scrolls");
        assert_eq!((flush.wheel.map(|w| w.dy), flush.gesture_transition), (Some(7.0), None), "the coast continues the gesture");
        trackpad(&mut c, 0.0, P::MomentumEnded);
        assert!(c.has_pending(), "the coast's end is due");
        assert_eq!(c.take_flush(), Some(CoalescedFlush { wheel: None, gesture_transition: Some(false) }));
        // A finger catching a coast ends it too, and a touch outside a gesture is nothing.
        trackpad(&mut c, 3.0, P::Momentum);
        c.take_flush();
        assert!(c.push(10.0, 20.0, 0.0, 0.0, P::Touched, false));
        assert_eq!(c.take_flush(), Some(CoalescedFlush { wheel: None, gesture_transition: Some(false) }));
        assert!(!c.push(10.0, 20.0, 0.0, 0.0, P::Touched, false) && !c.has_pending());
        // A gesture that begins and ends within one frame only scrolls.
        trackpad(&mut c, 2.0, P::Began);
        trackpad(&mut c, 0.0, P::Ended);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None));
    }

    #[test]
    fn discrete_mouse_wheel_never_latches_gesture_active() {
        let mut c = WheelCoalescer::default();
        assert!(c.push(5.0, 5.0, 0.0, 40.0, P::None, true));
        assert!(c.push(6.0, 6.0, 0.0, 40.0, P::Changed, true), "a phase on a mouse wheel opens no gesture");
        assert_eq!(c.take_flush(), Some(CoalescedFlush { wheel: Some(PendingWheel { x: 6.0, y: 6.0, dx: 0.0, dy: 80.0 }), gesture_transition: None }));
        assert!(!c.has_pending());
        c.push(6.0, 6.0, 0.0, 40.0, P::None, false);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None), "no phase is no gesture");
    }

    #[test]
    fn non_wheel_input_flushes_pending_scroll_first() {
        let mut c = WheelCoalescer::default();
        trackpad(&mut c, 4.0, P::Changed);
        assert_eq!(c.take_flush().and_then(|f| f.gesture_transition), Some(true));
        trackpad(&mut c, 9.0, P::Changed);
        let flush = c.cancel_gesture().expect("the scroll so far and the gesture's end");
        assert_eq!(flush.wheel.map(|w| w.dy), Some(9.0));
        assert_eq!(flush.gesture_transition, Some(false));
        assert!(!c.has_pending() && c.cancel_gesture().is_none(), "nothing left");
    }
}
