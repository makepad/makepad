//! Wheel and trackpad scrolls gathered into one page scroll per display frame.
//!
//! A 120 Hz trackpad delivers several scroll events between two frames; each
//! used to scroll, lay out and paint the page. [`WheelCoalescer`] sums them and
//! hands the page one wheel a frame. Trackpad gestures and smooth mouse-wheel
//! coasts defer `:hover` until scrolling settles. With smoothing disabled,
//! discrete wheel input scrolls in one step.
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

#[derive(Debug)]
pub(crate) struct WheelCoalescer {
    pending: Option<PendingWheel>,
    /// The trackpad says a gesture (or its coast) is under way.
    trackpad_gesture_active: bool,
    /// The gesture ended; the next flush ends it unless the coast takes over first.
    pending_gesture_end: bool,
    /// What the page was last told.
    runtime_gesture_active: bool,
    smooth_scroll: bool,
    smooth_x: f32,
    smooth_y: f32,
    smooth_dx: f32,
    smooth_dy: f32,
    last_smooth_time: Option<f64>,
}

impl Default for WheelCoalescer {
    fn default() -> Self {
        Self {
            pending: None,
            trackpad_gesture_active: false,
            pending_gesture_end: false,
            runtime_gesture_active: false,
            smooth_scroll: true,
            smooth_x: 0.0, smooth_y: 0.0,
            smooth_dx: 0.0, smooth_dy: 0.0,
            last_smooth_time: None,
        }
    }
}

impl WheelCoalescer {
    pub(crate) fn set_smooth_scroll(&mut self, enabled: bool) {
        self.smooth_scroll = enabled;
        if !enabled {
            self.stop_coast();
        }
    }

    pub(crate) fn smooth_scroll(&self) -> bool {
        self.smooth_scroll
    }

    fn stop_coast(&mut self) {
        self.smooth_dx = 0.0;
        self.smooth_dy = 0.0;
        self.last_smooth_time = None;
    }

    fn coasting(&self) -> bool {
        self.smooth_dx != 0.0 || self.smooth_dy != 0.0
    }

    pub(crate) fn update_smooth_pointer(&mut self, x: f32, y: f32) {
        if self.coasting() {
            (self.smooth_x, self.smooth_y) = (x, y);
        }
    }

    /// Takes one wheel event. Returns whether a flush is due at the next frame.
    pub(crate) fn push(&mut self, x: f32, y: f32, dx: f32, dy: f32, phase: SurfaceScrollPhase, is_mouse: bool) -> bool {
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };
        if !is_mouse && matches!(phase, SurfaceScrollPhase::Touched | SurfaceScrollPhase::Began) {
            self.stop_coast();
        }
        if self.smooth_scroll && (is_mouse || phase == SurfaceScrollPhase::None) {
            fn accumulate(rem: f32, delta: f32) -> f32 {
                if rem * delta < 0.0 { delta } else { (rem + delta).clamp(f32::MIN, f32::MAX) }
            }
            self.smooth_dx = accumulate(self.smooth_dx, dx);
            self.smooth_dy = accumulate(self.smooth_dy, dy);
            self.update_smooth_pointer(x, y);
        } else if dx != 0.0 || dy != 0.0 {
            let wheel = self.pending.get_or_insert(PendingWheel { x, y, dx: 0.0, dy: 0.0 });
            (wheel.x, wheel.y) = (x, y);
            wheel.dx += dx;
            wheel.dy += dy;
        }
        if !is_mouse {
            match phase {
                SurfaceScrollPhase::Began | SurfaceScrollPhase::Changed | SurfaceScrollPhase::Momentum => {
                    self.trackpad_gesture_active = true;
                    self.pending_gesture_end = false;
                }
                SurfaceScrollPhase::Ended | SurfaceScrollPhase::MomentumEnded => self.pending_gesture_end = true,
                // A finger caught the coast: the gesture ends, with no scroll of its own.
                SurfaceScrollPhase::Touched => {
                    self.pending_gesture_end = self.trackpad_gesture_active || self.runtime_gesture_active;
                }
                SurfaceScrollPhase::None => {}
            }
        }
        self.has_pending()
    }

    /// Whether the next frame has something to hand the page.
    pub(crate) fn has_pending(&self) -> bool {
        self.coasting() || self.has_pending_os_event()
    }

    pub(crate) fn has_pending_os_event(&self) -> bool {
        let want_active = self.trackpad_gesture_active || self.coasting();
        self.pending.is_some()
            || (self.pending_gesture_end && self.runtime_gesture_active && !self.coasting())
            || (self.trackpad_gesture_active && !self.runtime_gesture_active)
            || (!want_active && self.runtime_gesture_active)
    }

    /// One nominal display frame for test callers without a display timestamp.
    #[cfg(test)]
    pub(crate) fn take_flush(&mut self) -> Option<CoalescedFlush> {
        self.take_flush_at(self.last_smooth_time.unwrap_or(0.0) + 1.0 / 60.0)
    }

    pub(crate) fn take_flush_at(&mut self, now_secs: f64) -> Option<CoalescedFlush> {
        // Keep OS wheel deltas and their pointer/gesture intact on a mixed-device frame.
        if self.has_pending_os_event() || !self.coasting() {
            return self.take_pending();
        }
        let dt = match self.last_smooth_time {
            Some(prev) if now_secs.is_finite() => (now_secs - prev).clamp(1.0 / 240.0, 1.0 / 20.0),
            _ => 1.0 / 60.0,
        };
        let alpha = (1.0 - (-dt / 0.055_f64).exp()) as f32;
        fn step(rem: &mut f32, alpha: f32) -> f32 {
            let step = *rem * alpha;
            if (*rem - step).abs() < 0.25 {
                std::mem::take(rem)
            } else {
                *rem -= step;
                step
            }
        }
        let wheel = PendingWheel {
            x: self.smooth_x, y: self.smooth_y,
            dx: step(&mut self.smooth_dx, alpha), dy: step(&mut self.smooth_dy, alpha),
        };
        if !self.coasting() {
            self.last_smooth_time = None;
        } else if now_secs.is_finite() {
            self.last_smooth_time = Some(now_secs);
        }
        let transition = self.gesture_transition(self.coasting());
        Self::flush(Some(wheel), transition)
    }

    fn gesture_transition(&mut self, coast_active: bool) -> Option<bool> {
        if std::mem::take(&mut self.pending_gesture_end) {
            self.trackpad_gesture_active = false;
        }
        let active = self.trackpad_gesture_active || coast_active;
        let previous = std::mem::replace(&mut self.runtime_gesture_active, active);
        (active != previous).then_some(active)
    }

    /// An intervening input can drain gathered OS events without advancing the animation clock.
    pub(crate) fn take_pending(&mut self) -> Option<CoalescedFlush> {
        // Only a coast step can start deferral. OS input may preserve an ongoing coast.
        let transition = self.gesture_transition(self.coasting() && self.runtime_gesture_active);
        Self::flush(self.pending.take(), transition)
    }

    /// Deliver gathered OS wheel input and end trackpad ownership before a pointer
    /// move. A smooth wheel coast can keep deferring hover until its final frame.
    pub(crate) fn cancel_gesture(&mut self) -> Option<CoalescedFlush> {
        (self.trackpad_gesture_active, self.pending_gesture_end) = (false, false);
        self.take_pending()
    }

    pub(crate) fn cancel_all(&mut self) -> Option<CoalescedFlush> {
        self.stop_coast();
        self.cancel_gesture()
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
        c.set_smooth_scroll(false);
        assert!(c.push(5.0, 5.0, 0.0, 40.0, P::None, true));
        assert!(c.push(6.0, 6.0, 0.0, 40.0, P::Changed, true), "a phase on a mouse wheel opens no gesture");
        assert_eq!(c.take_flush(), Some(CoalescedFlush { wheel: Some(PendingWheel { x: 6.0, y: 6.0, dx: 0.0, dy: 80.0 }), gesture_transition: None }));
        assert!(!c.has_pending());
        c.push(6.0, 6.0, 0.0, 40.0, P::None, false);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None), "no phase is no gesture");
    }

    #[test]
    fn smooth_notches_conserve_both_axes_across_frames_and_follow_the_pointer() {
        let mut c = WheelCoalescer::default();
        assert!(c.smooth_scroll());
        c.push(1., 2., 12., 40., P::None, false);
        let flush = c.take_flush().unwrap();
        assert_eq!(flush.gesture_transition, Some(true), "defer hover before the first wheel");
        let first = flush.wheel.unwrap();
        assert!(first.dy > 0. && first.dy < 40.);
        c.push(3., 4., 8., 40., P::Changed, true);
        let mut total = (f64::from(first.dx), f64::from(first.dy));
        c.update_smooth_pointer(15., 25.);
        assert!(c.cancel_gesture().is_none());
        let flush = c.take_flush().unwrap();
        assert_eq!(flush.gesture_transition, None, "a move and another notch keep the coast open");
        let next = flush.wheel.unwrap();
        assert!((first.dy..40.).contains(&next.dy), "second notch joins the glide");
        total.0 += f64::from(next.dx);
        total.1 += f64::from(next.dy);
        for _ in 0..120 {
            let Some(flush) = c.take_flush() else { break };
            let w = flush.wheel.unwrap();
            assert_eq!(flush.gesture_transition, (!c.coasting()).then_some(false),
                "end deferral with the last wheel");
            assert_eq!((w.x, w.y), (15., 25.));
            total.0 += f64::from(w.dx);
            total.1 += f64::from(w.dy);
        }
        assert!(!c.has_pending());
        assert!((total.0 - 20.).abs() < 0.00001 && (total.1 - 80.).abs() < 0.00001);
        c.push(1., 2., 0., 0.1, P::None, true);
        let tiny = c.take_flush().unwrap();
        assert_eq!(tiny.wheel.unwrap().dy, 0.1);
        assert_eq!(tiny.gesture_transition, None, "a single-step coast needs no deferral");
        assert!(!c.has_pending());
    }

    #[test]
    fn reversal_is_per_axis_and_invalid_deltas_do_not_poison_a_coast() {
        let mut c = WheelCoalescer::default();
        c.push(0., 0., 20., 100., P::None, true);
        c.take_flush();
        c.push(0., 0., f32::NAN, -5., P::None, true);
        c.push(0., 0., f32::INFINITY, f32::NEG_INFINITY, P::None, true);
        let mut dy = 0.;
        while let Some(w) = c.take_flush().and_then(|f| f.wheel) {
            assert!(w.dx >= 0. && w.dy <= 0.);
            dy += w.dy;
        }
        assert!((dy + 5.).abs() < 0.00001);
    }

    #[test]
    fn presses_trackpad_contact_and_disabling_discard_only_the_coast() {
        let mut c = WheelCoalescer::default();
        for phase in [P::Touched, P::Began] {
            c.push(0., 0., 0., 100., P::None, true);
            c.take_flush();
            let raw = if phase == P::Began { 3. } else { 0. };
            trackpad(&mut c, raw, phase);
            let flush = c.take_flush().unwrap();
            assert_eq!(flush.wheel.map(|w| w.dy), (raw != 0.).then_some(raw));
            assert_eq!(flush.gesture_transition, (phase == P::Touched).then_some(false),
                "a touch ends the coast and a new trackpad gesture keeps hover deferred");
            assert!(!c.has_pending());
            c.cancel_all();
        }
        c.push(0., 0., 0., 100., P::None, true);
        c.take_flush();
        trackpad(&mut c, 4., P::Changed);
        let cancelled = c.cancel_all().unwrap();
        assert_eq!(cancelled.wheel.unwrap().dy, 4.);
        assert_eq!(cancelled.gesture_transition, Some(false));
        assert!(!c.has_pending());
        c.push(0., 0., 0., 100., P::None, true);
        assert_eq!(c.take_flush().unwrap().gesture_transition, Some(true));
        c.set_smooth_scroll(false);
        assert!(c.has_pending_os_event() && c.has_pending());
        assert_eq!(c.take_flush(), Some(CoalescedFlush { wheel: None, gesture_transition: Some(false) }));
        assert!(!c.has_pending());
        c.push(0., 0., 0., 80., P::None, true);
        assert_eq!(c.take_flush().unwrap().wheel.unwrap().dy, 80.);
        assert!(!c.has_pending());
    }

    #[test]
    fn smooth_clock_starts_immediately_and_clamps_display_intervals() {
        fn fraction(dt: f64) -> f32 { (1. - (-dt / 0.055).exp()) as f32 }
        let mut c = WheelCoalescer::default();
        for (now, dt) in [(50., 1./60.), (50.001, 1./240.), (51., 1./20.),
                          (51.+1./120., 1./120.), (f64::NAN, 1./60.)] {
            if !c.has_pending() { c.push(0., 0., 0., 100., P::None, true); }
            let remaining = c.smooth_dy;
            let w = c.take_flush_at(now).unwrap().wheel.unwrap();
            assert!((w.dy - remaining * fraction(dt)).abs() < 0.00001);
        }
        while c.take_flush().is_some() {}
        c.push(0., 0., 0., 100., P::None, true);
        assert!((c.take_flush_at(1000.).unwrap().wheel.unwrap().dy - 100.*fraction(1./60.)).abs() < 0.00001);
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
