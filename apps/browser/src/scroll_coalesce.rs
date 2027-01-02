//! Wheel and trackpad scrolls gathered into one page scroll per display frame.
//!
//! A 120 Hz trackpad delivers several scroll events between two frames; each
//! used to scroll, lay out and paint the page. [`WheelCoalescer`] sums them and
//! hands the page one wheel a frame. Trackpad gestures and smooth mouse-wheel
//! coasts defer `:hover` until scrolling settles. The page's listeners hear a
//! frame's notches once, whole. One a listener may cancel goes to the page
//! first ([`WheelStart::Ask`]) and glides once the page lets it through.
#![forbid(unsafe_code)]

use makepad_web_renderer::{wt, SurfaceScrollPhase};
use makepad_widgets::OsType;
use wt::input::WheelCoalescing;

/// Page px per point a mouse wheel reports. The platform's points suit widgets and differ by
/// backend; pages expect Chrome's distances: 40 px for each (already accelerated) macOS line of
/// 32 points, 120 px a notch in a Linux window (60 points), 100 px a notch on Windows (120) and
/// on a display the app or its window manager drives (40). A web page already gets browser px.
pub(crate) fn wheel_scale(os: &OsType) -> f32 {
    match os {
        OsType::Macos => 40. / 32.,
        OsType::Windows => 100. / 120.,
        OsType::LinuxDirect => 100. / 40.,
        OsType::LinuxWindow(_) => if cfg!(makepad_os) { 100. / 40. } else { 120. / 60. },
        _ => 1.,
    }
}

/// How long a glide takes, in seconds, from its latest notch to rest.
const GLIDE_SECS: f64 = 0.25;
/// A glide moves in whole 1/64 px, which an `f32` offset adds up exactly to 2^18 px: a page
/// lands where its notches add up to.
const GLIDE_STEPS_PER_PX: f64 = 64.;

/// One axis of a smooth scroll: a cubic from the speed it starts at to rest at `distance`.
/// `slope` is the starting speed in `distance / duration`. From 1.5 the speed only falls, and up
/// to 3 the cubic never overshoots; at 3 it takes off fastest and lands softest.
#[derive(Clone, Copy, Debug, Default)]
struct Glide {
    distance: f64,
    slope: f64,
    duration: f64,
    elapsed: f64,
    /// The part of `distance` not handed out yet.
    left: f64,
}

impl Glide {
    /// Px a second, signed.
    fn speed(&self) -> f64 {
        if self.left == 0. { return 0.; }
        let (m, s) = (self.slope, self.elapsed / self.duration);
        self.distance / self.duration * (m + (6. - 4. * m) * s + (3. * m - 6.) * s * s)
    }

    /// What is left with a notch of `delta` more: a turn the other way drops the old momentum.
    fn left_after(&self, delta: f32) -> f64 {
        let delta = f64::from(delta);
        if self.left * delta < 0. { delta } else { self.left + delta }
    }

    /// Heads for `distance` from here, never slower than it moves now.
    fn retarget(&mut self, distance: f64) {
        let speed = if self.left * distance > 0. { self.speed() } else { 0. };
        // A notch that joins a glide needs less of a kick than one that starts it.
        let (floor, duration) = if speed == 0. { (3., GLIDE_SECS) } else { (2., GLIDE_SECS.min(3. * distance / speed)) };
        let slope = (speed * duration / distance).clamp(floor, 3.);
        *self = Self { distance, slope, duration, elapsed: 0., left: distance };
    }

    /// Moves on by `dt` seconds; the steps of a glide sum to its distance.
    fn step(&mut self, dt: f64) -> f32 {
        if self.left == 0. { return 0.; }
        self.elapsed += dt;
        let (m, s) = (self.slope, (self.elapsed / self.duration).min(1.));
        let left = self.distance * (1. - s * (m + s * (3. - 2. * m + s * (m - 2.))));
        if s == 1. || left.abs() < 0.25 { return std::mem::take(&mut self.left) as f32; }
        let step = ((self.left - left) * GLIDE_STEPS_PER_PX).round() / GLIDE_STEPS_PER_PX;
        self.left -= step;
        step as f32
    }
}

/// How a gathered notch starts, settled by what is under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WheelStart {
    /// It glides, together with what is left of the running glide when it `joins` that one's
    /// target, else instead of it.
    Glide { joins: bool },
    /// The page hears it first and may cancel it. A running glide goes on meanwhile.
    Ask,
    /// The page takes it in one go: there is nothing to glide over.
    Whole,
}

/// The unanimated remainder of accepted wheels, where the latest of them was turned.
#[derive(Clone, Copy, Debug)]
struct Coast {
    x: f32,
    y: f32,
    dx: Glide,
    dy: Glide,
}

/// The scrolling gathered since the last flush, at the pointer's latest place.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PendingWheel {
    pub x: f32,
    pub y: f32,
    pub dx: f32,
    pub dy: f32,
}

/// What a flush hands the page, in this order: the gesture's start, the wheel asked about, the
/// wheel, the held pointer move, the gesture's end. The move goes ahead of the
/// end, so the page settles hover once, where the pointer rests.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct CoalescedFlush {
    /// A notch the page may cancel: heard whole now, scrolled once [`WheelCoalescer::allow`]ed.
    pub ask: Option<PendingWheel>,
    pub wheel: Option<PendingWheel>,
    /// `wheel` is one frame's step of a glide.
    pub glides: bool,
    /// The physical delta the page's wheel listeners hear with `wheel`, at its place: all of a
    /// wheel scrolled in one go, the notches a glide's step takes in, nothing of a later step.
    pub heard: Option<(f32, f32)>,
    pub pointer: Option<(f32, f32)>,
    pub gesture_transition: Option<GestureTransition>,
}

/// The scroll gesture edges a flush hands the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GestureTransition {
    Start,
    End,
    /// A gesture that began and ended since the last flush, holding a pointer move back:
    /// it starts ahead of the wheel and ends after the move.
    StartAndEnd,
}

impl GestureTransition {
    pub(crate) fn starts(self) -> bool {
        matches!(self, Self::Start | Self::StartAndEnd)
    }

    pub(crate) fn ends(self) -> bool {
        matches!(self, Self::End | Self::StartAndEnd)
    }
}

#[derive(Debug)]
pub(crate) struct WheelCoalescer {
    pending: Option<PendingWheel>,
    sent_this_frame: bool,
    /// An unphased trackpad event can look just like a mouse notch.
    last_mouse: bool,
    /// The trackpad says a gesture (or its coast) is under way.
    trackpad_gesture_active: bool,
    /// The gesture ended; the next flush ends it unless the coast takes over first.
    pending_gesture_end: bool,
    /// What the page was last told.
    runtime_gesture_active: bool,
    smooth_scroll: bool,
    /// Gathered physical input. Only this delta can go to a listener.
    notch: Option<PendingWheel>,
    /// Notches the page let through, for the next frame to glide by.
    allowed: Option<PendingWheel>,
    coast: Option<Coast>,
    last_smooth_time: Option<f64>,
    /// The display's refresh, which a glide's first step covers.
    frame_interval: f64,
    /// The latest pointer move not yet handed to the page.
    held_pointer: Option<(f32, f32)>,
    sent_pointer_this_frame: bool,
    /// The mouse buttons held down over the page, one bit per DOM `button`.
    buttons_down: [u64; 4],
}

impl Default for WheelCoalescer {
    fn default() -> Self {
        Self {
            pending: None,
            sent_this_frame: false,
            last_mouse: false,
            trackpad_gesture_active: false,
            pending_gesture_end: false,
            runtime_gesture_active: false,
            smooth_scroll: true,
            notch: None,
            allowed: None,
            coast: None,
            last_smooth_time: None,
            frame_interval: 1.0 / 60.0,
            held_pointer: None,
            sent_pointer_this_frame: false,
            buttons_down: [0; 4],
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

    pub(crate) fn set_frame_interval(&mut self, secs: f64) {
        self.frame_interval = secs;
    }

    pub(crate) fn stop_coast(&mut self) {
        // A press or a device change before vsync still delivers the
        // physical wheel. Only the animation already in flight ends.
        if self.pending.is_none() { self.pending = self.notch.take(); }
        (self.coast, self.allowed) = (None, None);
        self.last_smooth_time = None;
    }

    fn coasting(&self) -> bool {
        self.coast.is_some() || self.notch.is_some() || self.allowed.is_some()
    }

    /// The notch not yet started follows the pointer. A running glide keeps its target.
    pub(crate) fn update_smooth_pointer(&mut self, x: f32, y: f32) {
        if let Some(w) = &mut self.notch { (w.x, w.y) = (x, y); }
    }

    /// The page let the notch `w` it was asked about through: it glides from the next frame on.
    pub(crate) fn allow(&mut self, w: PendingWheel, joins: bool) {
        if !joins { (self.coast, self.allowed) = (None, None); }
        let gathered = self.allowed.get_or_insert(PendingWheel { dx: 0., dy: 0., ..w });
        // Turned back, the later notch wins, as in a glide.
        let add = |left: f32, delta: f32| if left * delta < 0. { delta } else { left + delta };
        *gathered = PendingWheel { dx: add(gathered.dx, w.dx), dy: add(gathered.dy, w.dy), ..w };
    }

    /// A different hit point, reversal at a possible limit, or change of
    /// device must not absorb a wheel still awaiting its frame.
    fn separates_wheel(&self, x: f32, y: f32, dx: f32, dy: f32, phase: SurfaceScrollPhase, is_mouse: bool, mode: WheelCoalescing) -> bool {
        let phased = !is_mouse && phase != SurfaceScrollPhase::None;
        if self.last_mouse != is_mouse || self.trackpad_gesture_active != phased {
            return self.has_pending() || self.is_gesture_active();
        }
        // A glide places each frame's step by itself, so only a turn back keeps notches apart.
        let mode = if self.notch.is_some() { WheelCoalescing::Axes } else { mode };
        (dx != 0. || dy != 0.) && self.notch.or(self.pending)
            .is_some_and(|w| (w.x, w.y) != (x, y) || !mode.can_sum(wt::Point::new(w.dx, w.dy), wt::Point::new(dx, dy)))
    }

    pub(crate) fn before_wheel(&mut self, x: f32, y: f32, dx: f32, dy: f32, phase: SurfaceScrollPhase, is_mouse: bool, mode: WheelCoalescing) -> Option<CoalescedFlush> {
        if !self.separates_wheel(x, y, dx, dy, phase, is_mouse, mode) { return None; }
        // A change of direction or target during the same trackpad gesture
        // delivers the previous movement without releasing deferred hover.
        if self.trackpad_gesture_active && !is_mouse && phase != SurfaceScrollPhase::None {
            self.take_pending()
        } else {
            self.cancel_all()
        }
    }

    pub(crate) fn pending_notch(&self) -> Option<PendingWheel> {
        self.notch
    }

    pub(crate) fn begin_frame(&mut self) {
        self.sent_this_frame = false;
        self.sent_pointer_this_frame = false;
    }

    /// An established cancelable target already owns this wheel. Give its
    /// listener the rest of the frame to react. Gather any further deltas
    /// for the next tick, preserving trackpad and coast transitions.
    pub(crate) fn take_site_wheel(&mut self, owns: impl FnOnce(PendingWheel) -> bool) -> Option<CoalescedFlush> {
        if self.sent_this_frame || self.trackpad_gesture_active || self.runtime_gesture_active
            || self.pending_gesture_end || self.coast.is_some() {
            return None;
        }
        let ((Some(wheel), None) | (None, Some(wheel))) = (self.notch, self.pending) else { return None };
        if !owns(wheel) { return None; }
        let ask = self.notch.take();
        self.stop_coast();
        if ask.is_none() { return self.take_pending(); }
        self.sent_this_frame = true;
        Some(CoalescedFlush { ask, ..Default::default() })
    }

    /// A scroll gesture is under way: the trackpad's, a coast, or the page's not yet told it ended.
    pub(crate) fn is_gesture_active(&self) -> bool {
        self.trackpad_gesture_active || self.runtime_gesture_active || self.coasting()
    }

    /// Follows the mouse buttons pressed and released over the page: while one is held,
    /// pointer moves are a drag.
    pub(crate) fn track_buttons(&mut self, input: &wt::WebInputEvent) {
        let (button, down) = match *input {
            wt::WebInputEvent::MouseDown { button, .. } => (button, true),
            wt::WebInputEvent::MouseUp { button, .. } => (button, false),
            _ => return,
        };
        let (word, bit) = (usize::from(button / 64), 1u64 << (button % 64));
        if down { self.buttons_down[word] |= bit } else { self.buttons_down[word] &= !bit }
    }

    /// Keeps only the latest pointer move.
    pub(crate) fn hold_pointer(&mut self, x: f32, y: f32) {
        self.held_pointer = Some((x, y));
    }

    #[cfg(test)]
    pub(crate) fn has_held_pointer(&self) -> bool {
        self.held_pointer.is_some()
    }

    /// Whether a held pointer move may go: no scroll gesture keeps it back, or a button is held
    /// (a drag). One the gesture kept back goes with the flush that ends it.
    pub(crate) fn pointer_due(&self) -> bool {
        self.held_pointer.is_some() && (self.buttons_down != [0; 4] || !self.is_gesture_active())
    }

    /// Let a drag listener work before the next animation frame. A move
    /// already delivered by that frame's flush uses the same slot.
    pub(crate) fn take_drag(&mut self) -> Option<CoalescedFlush> {
        if self.buttons_down == [0; 4] || self.sent_pointer_this_frame || self.has_pending() || self.is_gesture_active() {
            return None;
        }
        self.release_pointer(false)
    }

    /// Hands over the held pointer move when it is due, or always when `force` is set by
    /// non-scroll input: after the gathered wheel and ahead of the trackpad gesture's end.
    pub(crate) fn release_pointer(&mut self, force: bool) -> Option<CoalescedFlush> {
        if self.held_pointer.is_none() || (!force && !self.pointer_due()) {
            return None;
        }
        if self.notch.is_some() { self.stop_coast(); }
        // A gesture's end takes the move itself; otherwise it goes after the wheel.
        let mut flush = self.cancel_gesture().unwrap_or_default();
        flush.pointer = flush.pointer.or(self.held_pointer.take());
        self.sent_pointer_this_frame = true;
        Some(flush)
    }

    pub(crate) fn clear_held_pointer(&mut self) {
        self.held_pointer = None;
    }

    /// Takes one wheel event. Returns whether a flush is due at the next frame.
    pub(crate) fn push(&mut self, x: f32, y: f32, dx: f32, dy: f32, phase: SurfaceScrollPhase, is_mouse: bool) -> bool {
        self.last_mouse = is_mouse;
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };
        if !is_mouse && matches!(phase, SurfaceScrollPhase::Touched | SurfaceScrollPhase::Began) {
            self.stop_coast();
        }
        if dx != 0.0 || dy != 0.0 {
            let smooth = self.smooth_scroll && (is_mouse || phase == SurfaceScrollPhase::None);
            let gathered = if smooth { &mut self.notch } else { &mut self.pending };
            let wheel = gathered.get_or_insert(PendingWheel { x, y, dx: 0.0, dy: 0.0 });
            (wheel.x, wheel.y) = (x, y);
            wheel.dx = (wheel.dx + dx).clamp(f32::MIN, f32::MAX);
            wheel.dy = (wheel.dy + dy).clamp(f32::MIN, f32::MAX);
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

    #[cfg(test)]
    fn take_flush_at(&mut self, now_secs: f64) -> Option<CoalescedFlush> {
        self.take_flush_when(now_secs, |_| WheelStart::Glide { joins: true })
    }

    /// The frame's part of the scrolling. `start` settles how a newly gathered notch goes; the
    /// running glide needs no such answer again, whatever it brings under the pointer.
    pub(crate) fn take_flush_when(&mut self, now_secs: f64, start: impl FnOnce(PendingWheel) -> WheelStart) -> Option<CoalescedFlush> {
        // Keep OS wheel deltas and their pointer/gesture intact on a mixed-device frame.
        if self.has_pending_os_event() || !self.coasting() { return self.take_pending(); }
        let (mut notch, mut ask) = (self.notch.take(), None);
        if let Some(w) = notch {
            match start(w) {
                WheelStart::Glide { joins: true } => {}
                WheelStart::Glide { joins: false } => (self.coast, self.allowed) = (None, None),
                WheelStart::Ask => ask = notch.take(),
                WheelStart::Whole => {
                    self.stop_coast();
                    let transition = self.gesture_transition(false);
                    return self.flush(notch, notch, transition);
                }
            }
        }
        for w in [self.allowed.take(), notch].into_iter().flatten() {
            let coast = self.coast.get_or_insert(Coast { x: w.x, y: w.y, dx: Glide::default(), dy: Glide::default() });
            (coast.x, coast.y) = (w.x, w.y);
            for (glide, delta) in [(&mut coast.dx, w.dx), (&mut coast.dy, w.dy)] {
                if delta != 0. { glide.retarget(glide.left_after(delta)); }
            }
        }
        let dt = match self.last_smooth_time {
            Some(prev) if now_secs.is_finite() => now_secs - prev,
            _ => self.frame_interval,
        }.clamp(1.0 / 240.0, 1.0 / 20.0);
        let wheel = self.coast.as_mut().map(|c| PendingWheel { x: c.x, y: c.y, dx: c.dx.step(dt), dy: c.dy.step(dt) });
        self.coast = self.coast.filter(|c| c.dx.left != 0. || c.dy.left != 0.);
        if !self.coasting() {
            self.last_smooth_time = None;
        } else if now_secs.is_finite() {
            self.last_smooth_time = Some(now_secs);
        }
        self.sent_this_frame |= ask.is_some();
        let transition = self.gesture_transition(self.coasting());
        let flush = self.flush(wheel, notch, transition);
        if flush.is_none() && ask.is_none() { return None; }
        Some(CoalescedFlush { ask, glides: wheel.is_some(), ..flush.unwrap_or_default() })
    }

    fn gesture_transition(&mut self, coast_active: bool) -> Option<GestureTransition> {
        let ended = std::mem::take(&mut self.pending_gesture_end) && std::mem::take(&mut self.trackpad_gesture_active);
        let active = self.trackpad_gesture_active || coast_active;
        let previous = std::mem::replace(&mut self.runtime_gesture_active, active);
        match (previous, active) {
            (false, true) => Some(GestureTransition::Start),
            (true, false) => Some(GestureTransition::End),
            // Began and ended unseen: the page hears both around a move the gesture held, so
            // the wheel defers hover to where the pointer rests. Without one it only scrolls.
            (false, false) if ended && self.held_pointer.is_some() => Some(GestureTransition::StartAndEnd),
            _ => None,
        }
    }

    /// An intervening input can drain gathered OS events without advancing the animation clock.
    pub(crate) fn take_pending(&mut self) -> Option<CoalescedFlush> {
        // Only a coast step can start deferral. OS input may preserve an ongoing coast.
        let transition = self.gesture_transition(self.coasting() && self.runtime_gesture_active);
        let wheel = self.pending.take();
        self.flush(wheel, wheel, transition)
    }

    /// Deliver gathered OS wheel input and end trackpad ownership before a pointer
    /// move. A smooth wheel coast can keep deferring hover until its final frame.
    pub(crate) fn cancel_gesture(&mut self) -> Option<CoalescedFlush> {
        self.pending_gesture_end = true;
        self.take_pending()
    }

    pub(crate) fn cancel_all(&mut self) -> Option<CoalescedFlush> {
        self.stop_coast();
        self.cancel_gesture()
    }

    /// The flush of `wheel`, with the physical input of `heard`, and `gesture_transition`; a
    /// gesture's end takes the move it held.
    fn flush(&mut self, wheel: Option<PendingWheel>, heard: Option<PendingWheel>, gesture_transition: Option<GestureTransition>) -> Option<CoalescedFlush> {
        self.sent_this_frame |= wheel.is_some();
        let heard = heard.map(|w| (w.dx, w.dy));
        let pointer = if gesture_transition.is_some_and(GestureTransition::ends) { self.held_pointer.take() } else { None };
        self.sent_pointer_this_frame |= pointer.is_some();
        (wheel.is_some() || gesture_transition.is_some()).then_some(CoalescedFlush { wheel, heard, pointer, gesture_transition, ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GestureTransition as G;
    use SurfaceScrollPhase as P;
    use WheelCoalescing::*;

    fn trackpad(c: &mut WheelCoalescer, dy: f32, phase: SurfaceScrollPhase) -> bool {
        c.push(10.0, 20.0 + dy, 0.0, dy, phase, false)
    }

    #[test]
    fn site_wheel_can_lead_a_frame_without_bypassing_coalescing() {
        for smooth in [true, false] {
            let mut c = WheelCoalescer::default();
            c.set_smooth_scroll(smooth);
            c.push(1., 2., 0., 3., P::None, true);
            assert!(c.take_site_wheel(|_| false).is_none());
            let first = c.take_site_wheel(|w| (w.x, w.y) == (1., 2.)).unwrap();
            let notch = |flush: CoalescedFlush| if smooth { flush.ask } else { flush.wheel }.unwrap().dy;
            assert_eq!(notch(first), 3., "a smooth notch only asks");
            assert_eq!(first.gesture_transition, None);
            assert!(!c.has_pending());
            for dy in [4., 5.] {
                c.push(1., 2., 0., dy, P::None, true);
                assert!(c.take_site_wheel(|_| true).is_none());
            }
            c.begin_frame();
            assert_eq!(c.take_flush_when(1., |_| WheelStart::Whole).unwrap().wheel.unwrap().dy, 9.);
            c.push(1., 2., 0., 6., P::None, true);
            assert!(c.take_site_wheel(|_| true).is_none());
            c.begin_frame();
            assert_eq!(notch(c.take_site_wheel(|_| true).unwrap()), 6.);
            c.begin_frame();
            trackpad(&mut c, 2., P::Began);
            assert!(c.take_site_wheel(|_| true).is_none());
            assert_eq!(c.take_flush().unwrap().gesture_transition, Some(G::Start));
        }
    }

    #[test]
    fn coalesces_multiple_trackpad_events_into_single_vsync_delta() {
        let mut c = WheelCoalescer::default();
        assert!(trackpad(&mut c, 3.0, P::Began) && trackpad(&mut c, 4.0, P::Changed) && trackpad(&mut c, 5.0, P::Changed));
        let flush = c.take_flush().expect("a flush");
        assert_eq!(flush.wheel, Some(PendingWheel { x: 10.0, y: 25.0, dx: 0.0, dy: 12.0 }), "one summed wheel at the latest place");
        assert_eq!(flush.gesture_transition, Some(G::Start), "the page hears the gesture start");
        assert!(!c.has_pending() && c.take_flush().is_none(), "nothing more until the next event");
        trackpad(&mut c, 2.0, P::Changed);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None), "the gesture starts once");
    }

    /// A trackpad gesture opens with a still `Began`: it asks for a frame (the display link runs
    /// again before the first move) and starts the gesture there, so the first move scrolls on
    /// the very next frame.
    #[test]
    fn still_began_starts_the_gesture_a_frame_ahead_of_its_first_move() {
        let mut c = WheelCoalescer::default();
        assert!(trackpad(&mut c, 0.0, P::Began), "a still Began asks for the next frame");
        let start = c.take_flush().expect("the start frame");
        assert_eq!((start.wheel, start.gesture_transition), (None, Some(G::Start)), "it starts the gesture, with no scroll");
        assert!(!c.has_pending(), "no frames while the finger rests");
        assert!(trackpad(&mut c, 6.0, P::Changed), "the first move asks for the next frame");
        let first = c.take_flush().expect("the first move's frame");
        assert_eq!((first.wheel.map(|w| w.dy), first.gesture_transition), (Some(6.0), None), "that frame scrolls it");
    }

    #[test]
    fn ended_then_momentum_does_not_flush_premature_gesture_end() {
        let mut c = WheelCoalescer::default();
        trackpad(&mut c, 4.0, P::Changed);
        assert_eq!(c.take_flush().and_then(|f| f.gesture_transition), Some(G::Start));
        trackpad(&mut c, 1.0, P::Ended);
        trackpad(&mut c, 6.0, P::Momentum);
        let flush = c.take_flush().expect("the coast scrolls");
        assert_eq!((flush.wheel.map(|w| w.dy), flush.gesture_transition), (Some(7.0), None), "the coast continues the gesture");
        trackpad(&mut c, 0.0, P::MomentumEnded);
        assert!(c.has_pending(), "the coast's end is due");
        assert_eq!(c.take_flush(), Some(CoalescedFlush { gesture_transition: Some(G::End), ..Default::default() }));
        // A finger catching a coast ends it too, and a touch outside a gesture is nothing.
        trackpad(&mut c, 3.0, P::Momentum);
        c.take_flush();
        assert!(c.push(10.0, 20.0, 0.0, 0.0, P::Touched, false));
        assert_eq!(c.take_flush(), Some(CoalescedFlush { gesture_transition: Some(G::End), ..Default::default() }));
        assert!(!c.push(10.0, 20.0, 0.0, 0.0, P::Touched, false) && !c.has_pending());
        // A gesture that begins and ends within one frame only scrolls.
        trackpad(&mut c, 2.0, P::Began);
        trackpad(&mut c, 0.0, P::Ended);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None));
        // With a move it held, the page hears both edges: the wheel defers hover to the move.
        for release in [false, true] {
            trackpad(&mut c, 2.0, P::Began);
            c.hold_pointer(5.0, 6.0);
            trackpad(&mut c, 0.0, P::Ended);
            let flush = if release { c.release_pointer(true) } else { c.take_flush() };
            let flush = flush.expect("the scroll and the move");
            assert_eq!((flush.wheel.map(|w| w.dy), flush.pointer, flush.gesture_transition),
                (Some(2.0), Some((5.0, 6.0)), Some(G::StartAndEnd)), "released by other input: {release}");
            assert!(!c.is_gesture_active() && !c.has_pending() && !c.has_held_pointer());
        }
    }

    #[test]
    fn discrete_mouse_wheel_never_latches_gesture_active() {
        let mut c = WheelCoalescer::default();
        c.set_smooth_scroll(false);
        assert!(c.push(5.0, 5.0, 0.0, 40.0, P::None, true));
        assert!(c.push(6.0, 6.0, 0.0, 40.0, P::Changed, true), "a phase on a mouse wheel opens no gesture");
        assert_eq!(c.take_flush(), Some(CoalescedFlush {
            wheel: Some(PendingWheel { x: 6.0, y: 6.0, dx: 0.0, dy: 80.0 }), heard: Some((0.0, 80.0)), ..Default::default()
        }));
        assert!(!c.has_pending());
        c.push(6.0, 6.0, 0.0, 40.0, P::None, false);
        assert_eq!(c.take_flush().map(|f| f.gesture_transition), Some(None), "no phase is no gesture");
    }

    #[test]
    fn phased_wheels_split_on_device_changes_without_losing_unsmoothed_input() {
        let mut c = WheelCoalescer::default();
        c.set_smooth_scroll(false);
        c.push(20., 30., 0., 4., P::None, true);
        let first = c.before_wheel(20., 30., 0., 5., P::Began, false, Axes).unwrap();
        assert_eq!((first.wheel.unwrap().dy, first.gesture_transition), (4., None));
        c.push(20., 30., 0., 5., P::Began, false);
        assert!(c.before_wheel(20., 30., 0., 6., P::Changed, false, Axes).is_none());
        c.push(20., 30., 0., 6., P::Changed, false);
        let first = c.before_wheel(20., 30., 0., -3., P::Changed, false, Axes).unwrap();
        assert_eq!((first.wheel.unwrap().dy, first.gesture_transition), (11., Some(G::Start)));
        c.push(20., 30., 0., -3., P::Changed, false);
        let last = c.before_wheel(20., 30., 0., -5., P::None, true, Axes).unwrap();
        assert_eq!((last.wheel.unwrap().dy, last.gesture_transition), (-3., Some(G::End)));
        assert!(!c.is_gesture_active() && !c.has_pending());
    }

    #[test]
    fn turning_through_a_rotated_scrollport_keeps_each_leg_at_an_edge() {
        for mode in [Axes, Parallel] {
            let mut c = WheelCoalescer::default();
            c.push(20., 30., 5., 0., P::Began, false);
            assert!(c.before_wheel(20., 30., 5., 0., P::Changed, false, mode).is_none());
            c.push(20., 30., 5., 0., P::Changed, false);
            let first = c.before_wheel(20., 30., 0., 10., P::Changed, false, mode);
            c.push(20., 30., 0., 10., P::Changed, false);
            let last = c.take_flush().unwrap().wheel.unwrap();
            if mode == Parallel {
                let w = first.unwrap().wheel.unwrap();
                assert_eq!((w.dx, w.dy, last.dx, last.dy), (10., 0., 0., 10.));
            } else {
                assert!(first.is_none());
                assert_eq!((last.dx, last.dy), (10., 10.));
            }
        }
    }

    #[test]
    fn projected_handoffs_keep_even_identical_wheel_steps() {
        for (mouse, phase) in [(true, P::None), (false, P::Changed)] {
            let mut c = WheelCoalescer::default();
            c.set_smooth_scroll(false);
            c.push(20., 30., 0., 10., phase, mouse);
            let first = c.before_wheel(20., 30., 0., 10., phase, mouse, Separate).unwrap();
            assert_eq!(first.wheel.unwrap().dy, 10.);
            c.push(20., 30., 0., 10., phase, mouse);
            assert_eq!(c.cancel_all().unwrap().wheel.unwrap().dy, 10.);
        }
        // A glide places its steps one by one: fast notches never stop it, on any page.
        let mut c = WheelCoalescer::default();
        let mut dy = 0.;
        for frame in 0..6 {
            for _ in 0..3 {
                assert!(c.before_wheel(20., 30., 0., 10., P::None, true, Separate).is_none());
                c.push(20., 30., 0., 10., P::None, true);
            }
            let flush = c.take_flush_at(f64::from(frame) / 60.).unwrap();
            assert!(flush.glides && flush.wheel.unwrap().dy > 0.);
            dy += flush.wheel.unwrap().dy;
        }
        while let Some(w) = c.take_flush().and_then(|f| f.wheel) { dy += w.dy; }
        assert_eq!(dy, 180.);
    }

    #[test]
    fn a_cancelable_notch_is_asked_about_once_and_glides_when_allowed() {
        let mut c = WheelCoalescer::default();
        for _ in 0..16 { c.push(10., 20., 0.25, 2., P::None, true); }
        let wheel = PendingWheel { x: 10., y: 20., dx: 4., dy: 32. };
        let asked = c.take_flush_when(1., |w| { assert_eq!(w, wheel); WheelStart::Ask });
        assert_eq!(asked, Some(CoalescedFlush { ask: Some(wheel), ..Default::default() }));
        assert!(!c.has_pending() && !c.is_gesture_active(), "nothing moves until the page answers");
        c.allow(wheel, false);
        let first = c.take_flush_when(1.02, |_| panic!("no new input")).unwrap();
        assert!(first.glides && first.heard.is_none() && first.wheel.unwrap().dy > 0.);
        assert_eq!(first.gesture_transition, Some(G::Start));
        // Another notch is asked about while the glide goes on, then joins it.
        c.push(10., 20., 0., 32., P::None, true);
        let both = c.take_flush_when(1.03, |_| WheelStart::Ask).unwrap();
        assert!(both.ask.is_some_and(|w| w.dy == 32.) && both.wheel.unwrap().dy > 0.);
        c.allow(PendingWheel { dx: 0., dy: 32., ..wheel }, true);
        let mut dy = first.wheel.unwrap().dy + both.wheel.unwrap().dy;
        while let Some(w) = c.take_flush().and_then(|f| f.wheel) { dy += w.dy; }
        assert_eq!(dy, 64., "every pixel let through is scrolled");
    }

    #[test]
    fn a_notch_with_another_target_replaces_the_glide_and_a_pointer_move_does_not() {
        let mut c = WheelCoalescer::default();
        c.push(10., 20., 0., 100., P::None, true);
        c.take_flush_when(1., |_| WheelStart::Glide { joins: false });
        c.hold_pointer(300., 400.);
        let step = c.take_flush_when(1.02, |_| panic!("no new input")).unwrap().wheel.unwrap();
        assert_eq!((step.x, step.y), (10., 20.), "a glide keeps its place");
        c.push(300., 400., 0., 8., P::None, true);
        let mut dy = c.take_flush_when(1.04, |_| WheelStart::Glide { joins: false }).unwrap().wheel.unwrap().dy;
        while let Some(w) = c.take_flush().and_then(|f| f.wheel) { dy += w.dy; }
        assert_eq!(dy, 8., "the new target scrolls by its own notch alone");
        // With nothing to glide over, the page takes the notch whole.
        c.push(10., 20., 0., 32., P::None, true);
        let whole = c.take_flush_when(9., |_| WheelStart::Whole).unwrap();
        assert_eq!((whole.wheel.unwrap().dy, whole.heard, whole.glides), (32., Some((0., 32.)), false));
        c.push(10., 20., 4., 32., P::None, true);
        let pressed = c.cancel_all().unwrap();
        assert_eq!((pressed.wheel.unwrap().dy, pressed.glides), (32., false), "a press before vsync preserves the physical wheel");
    }

    #[test]
    fn smooth_notches_conserve_both_axes_across_frames_and_follow_the_pointer() {
        let mut c = WheelCoalescer::default();
        assert!(c.smooth_scroll());
        c.push(1., 2., 12., 40., P::None, false);
        let flush = c.take_flush().unwrap();
        assert_eq!(flush.gesture_transition, Some(G::Start), "defer hover before the first wheel");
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
            assert_eq!(flush.gesture_transition, (!c.coasting()).then_some(G::End),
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
    fn a_glide_is_heard_once_per_notch_and_a_whole_wheel_as_itself() {
        let mut c = WheelCoalescer::default();
        c.push(1., 2., 0., 30., P::None, true);
        c.push(1., 2., 0., 10., P::None, true);
        let first = c.take_flush().unwrap();
        assert_eq!(first.heard, Some((0., 40.)), "the frame's notch, whole");
        assert!(first.wheel.unwrap().dy < 40.);
        let step = c.take_flush().unwrap();
        assert!(step.wheel.is_some() && step.heard.is_none(), "a later step is not heard again");
        c.push(1., 2., 0., 20., P::None, true);
        assert_eq!(c.take_flush().unwrap().heard, Some((0., 20.)), "a notch joining the glide is heard alone");
        c.push(1., 2., 0., 8., P::None, true);
        let site = c.take_flush_when(10., |_| WheelStart::Whole).unwrap();
        assert_eq!((site.wheel.map(|w| w.dy), site.heard), (Some(8.), Some((0., 8.))), "the site places it whole");
        trackpad(&mut c, 5., P::Changed);
        let pad = c.take_flush().unwrap();
        assert_eq!((pad.wheel.map(|w| w.dy), pad.heard), (Some(5.), Some((0., 5.))));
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
            assert_eq!(flush.gesture_transition, (phase == P::Touched).then_some(G::End),
                "a touch ends the coast and a new trackpad gesture keeps hover deferred");
            assert!(!c.has_pending());
            c.cancel_all();
        }
        c.push(0., 0., 0., 100., P::None, true);
        c.take_flush();
        trackpad(&mut c, 4., P::Changed);
        let cancelled = c.cancel_all().unwrap();
        assert_eq!(cancelled.wheel.unwrap().dy, 4.);
        assert_eq!(cancelled.gesture_transition, Some(G::End));
        assert!(!c.has_pending());
        c.push(0., 0., 0., 100., P::None, true);
        assert_eq!(c.take_flush().unwrap().gesture_transition, Some(G::Start));
        c.hold_pointer(2., 3.);
        c.set_smooth_scroll(false);
        assert!(c.has_pending_os_event() && c.has_pending() && !c.pointer_due());
        assert_eq!(c.take_flush(), Some(CoalescedFlush { pointer: Some((2., 3.)), gesture_transition: Some(G::End), ..Default::default() }));
        assert!(!c.has_pending());
        c.push(0., 0., 0., 80., P::None, true);
        assert_eq!(c.take_flush().unwrap().wheel.unwrap().dy, 80.);
        assert!(!c.has_pending());
    }

    #[test]
    fn coasting_distance_tracks_elapsed_time_at_120_hz() {
        let distance = |hz: u32| {
            let mut c = WheelCoalescer::default();
            c.push(0., 0., 0., 300., P::None, true);
            c.take_flush_at(0.);
            (1..=hz / 20).map(|i| c.take_flush_at(i as f64 / hz as f64).unwrap().wheel.unwrap().dy).sum::<f32>()
        };
        assert!((distance(120) - distance(60)).abs() <= 1. / 64.);
    }

    #[test]
    fn smooth_clock_starts_immediately_and_clamps_display_intervals() {
        // A 100 px glide of 250 ms, slowing to rest.
        fn at(secs: f64) -> f64 { 100. * (1. - (1. - secs / 0.25).powi(3)) }
        let mut c = WheelCoalescer::default();
        c.push(0., 0., 0., 100., P::None, true);
        let (mut secs, mut now) = (0., 50.);
        for (wait, dt) in [(0., 1./60.), (0.001, 1./240.), (1., 1./20.), (1./120., 1./120.), (f64::NAN, 1./60.)] {
            now += wait;
            let w = c.take_flush_at(now).unwrap().wheel.unwrap();
            assert!((f64::from(w.dy) - (at(secs + dt) - at(secs))).abs() <= 1. / 64.);
            secs += dt;
        }
        while c.take_flush().is_some() {}
        c.set_frame_interval(1. / 120.);
        c.push(0., 0., 0., 100., P::None, true);
        assert!((f64::from(c.take_flush_at(1000.).unwrap().wheel.unwrap().dy) - at(1. / 120.)).abs() <= 1. / 64.);
    }

    /// The steps of a glide to its end at `hz`, turning `notch(frame)` ahead of each frame.
    fn glide(hz: u32, frames: usize, notch: impl Fn(usize) -> f32) -> Vec<f32> {
        let mut c = WheelCoalescer::default();
        c.set_frame_interval(1. / f64::from(hz));
        let mut steps = Vec::new();
        for frame in 0.. {
            if frame < frames && notch(frame) != 0. { c.push(0., 0., 0., notch(frame), P::None, true); }
            if frame >= frames && !c.has_pending() { break; }
            assert!(frame < 1000, "a glide settles");
            // Each flush but the last leaves the next frame due.
            let flush = c.take_flush_at(frame as f64 / f64::from(hz));
            steps.push(flush.and_then(|f| f.wheel).map_or(0., |w| w.dy));
        }
        steps
    }

    #[test]
    fn a_notch_starts_at_once_slows_to_rest_and_lands_exactly() {
        for (hz, frames) in [(60, 12..=18), (120, 24..=34)] {
            for notch in [4., 40., 100., 120., -100.] {
                let steps = glide(hz, 1, |_| notch);
                // The offset adds up in `f32` on the page: a long way down it still lands exactly.
                assert_eq!(steps.iter().fold(100_000.0f32, |at, step| at + step), 100_000. + notch);
                assert!(steps[0] / notch > 0.05 && steps[0] / notch < 0.2, "crisp, no jump: {steps:?}");
                if notch.abs() < 40. { continue; }
                assert!(frames.contains(&steps.len()), "{} frames at {hz} Hz", steps.len());
                // The last step also takes the sub-pixel rest.
                assert!(steps[..steps.len() - 1].windows(2).all(|w| w[1] / w[0] > 0. && w[1] / w[0] <= 1.), "{steps:?}");
                assert!(steps.last().unwrap().abs() < 1.);
            }
        }
    }

    #[test]
    fn a_spinning_wheel_keeps_its_speed_and_every_pixel() {
        for hz in [60, 120] {
            for every in [1, 2, 3, 5, 8] {
                let turned = |frame: usize| if frame % every == 0 { 100. } else { 0. };
                let frames = every * 12;
                let steps = glide(hz, frames, turned);
                assert_eq!(steps.iter().map(|&s| f64::from(s)).sum::<f64>().round(), 1200.);
                assert!(steps.iter().all(|&s| s > 0.), "no stall or reversal: {steps:?}");
                for frame in (every..frames).step_by(every) {
                    assert!(steps[frame] >= steps[frame - 1] * 0.9, "a notch never brakes the glide: {steps:?}");
                }
            }
        }
        // A fast wheel's fine counts, and a small notch at full speed, do not brake it either.
        let steps = glide(120, 10, |frame| if frame == 0 { 400. } else { 1. });
        assert_eq!(steps.iter().map(|&s| f64::from(s)).sum::<f64>().round(), 409.);
        assert!(steps[1..10].windows(2).all(|w| w[1] > w[0] * 0.8), "{steps:?}");
    }

    #[test]
    fn turning_back_drops_the_old_momentum_at_once() {
        for frame in 1..10 {
            let steps = glide(60, 10, |f| if f == 0 { 100. } else if f == frame { -100. } else { 0. });
            assert!(steps[..frame].iter().all(|&s| s > 0.));
            assert!(steps[frame] < -10. && steps[frame..].iter().all(|&s| s <= 0.), "{steps:?}");
            assert_eq!(steps[frame..].iter().map(|&s| f64::from(s)).sum::<f64>().round(), -100.);
        }
    }

    #[test]
    fn trackpad_deltas_pass_unchanged_in_their_own_frame() {
        let mut c = WheelCoalescer::default();
        for (i, (dy, phase)) in [(0.3, P::Began), (17.25, P::Changed), (-3.5, P::Changed), (1., P::Ended), (240., P::Momentum), (0.1, P::Momentum)]
            .into_iter().enumerate() {
            c.push(0., 0., -dy, dy, phase, false);
            let flush = c.take_flush_at(i as f64 / 120.).unwrap();
            assert_eq!(flush.wheel, Some(PendingWheel { x: 0., y: 0., dx: -dy, dy }));
            assert!(!c.coasting());
        }
    }

    #[test]
    fn a_notch_moves_a_page_as_far_as_chrome() {
        let window = OsType::LinuxWindow(Default::default());
        for (os, points, px) in [(OsType::Macos, 3.2, 4.), (OsType::Macos, 32., 40.), (OsType::Windows, 120., 100.),
            (OsType::LinuxDirect, 40., 100.), (window, 60., 120.), (OsType::Unknown, 32., 32.)] {
            assert!((points * wheel_scale(&os) - px).abs() < 0.0001, "{points} points");
        }
    }

    #[test]
    fn non_wheel_input_flushes_pending_scroll_first() {
        let mut c = WheelCoalescer::default();
        trackpad(&mut c, 4.0, P::Changed);
        assert_eq!(c.take_flush().and_then(|f| f.gesture_transition), Some(G::Start));
        trackpad(&mut c, 9.0, P::Changed);
        let flush = c.cancel_gesture().expect("the scroll so far and the gesture's end");
        assert_eq!(flush.wheel.map(|w| w.dy), Some(9.0));
        assert_eq!(flush.gesture_transition, Some(G::End));
        assert!(!c.has_pending() && c.cancel_gesture().is_none(), "nothing left");
    }

    #[test]
    fn pointer_move_waits_for_the_end_of_a_scroll_gesture() {
        let mut c = WheelCoalescer::default();
        trackpad(&mut c, 4.0, P::Changed);
        c.take_flush();
        c.hold_pointer(1.0, 2.0);
        c.hold_pointer(3.0, 4.0);
        assert!(c.is_gesture_active() && !c.pointer_due());
        assert_eq!(c.release_pointer(false), None, "held during the gesture");
        trackpad(&mut c, 2.0, P::Changed);
        assert_eq!(c.take_flush().map(|f| f.pointer), Some(None), "the gesture goes on without it");
        trackpad(&mut c, 0.0, P::Ended);
        assert_eq!(c.release_pointer(false), None, "the page has not heard the end yet");
        let end = CoalescedFlush { pointer: Some((3.0, 4.0)), gesture_transition: Some(G::End), ..Default::default() };
        assert_eq!(c.take_flush(), Some(end), "only the latest move, ahead of the end");
        assert_eq!(c.release_pointer(true), None, "sent once");
    }

    #[test]
    fn pointer_move_is_held_during_a_coast_and_free_without_a_gesture() {
        let mut c = WheelCoalescer::default();
        c.hold_pointer(5.0, 6.0);
        let free = CoalescedFlush { pointer: Some((5.0, 6.0)), ..Default::default() };
        assert_eq!(c.release_pointer(false), Some(free), "no gesture, no wait");
        c.push(0., 0., 0., 100., P::None, true);
        c.take_flush();
        c.hold_pointer(7.0, 8.0);
        assert!(c.is_gesture_active() && c.release_pointer(false).is_none());
        let mut last = None;
        while let Some(flush) = c.take_flush() {
            last = Some(flush);
        }
        assert!(!c.is_gesture_active() && !c.pointer_due());
        assert_eq!(last.map(|f| (f.pointer, f.gesture_transition)), Some((Some((7.0, 8.0)), Some(G::End))),
            "the coast's last step carries the move ahead of its end");
    }

    #[test]
    fn held_buttons_and_other_input_release_the_pointer_move() {
        let press = |button, down| if down {
            wt::WebInputEvent::MouseDown { x: 0., y: 0., button, clicks: 1 }
        } else {
            wt::WebInputEvent::MouseUp { x: 0., y: 0., button }
        };
        let mut c = WheelCoalescer::default();
        trackpad(&mut c, 4.0, P::Changed);
        c.take_flush();
        c.track_buttons(&press(0, true));
        c.track_buttons(&press(2, true));
        c.track_buttons(&press(0, false));
        c.hold_pointer(1.0, 2.0);
        assert!(c.is_gesture_active() && c.pointer_due(), "a drag on the button still held is never delayed");
        c.track_buttons(&press(2, false));
        assert!(!c.pointer_due(), "with every button up the move waits");
        let flush = c.release_pointer(true).expect("other input does not wait");
        assert_eq!((flush.pointer, flush.gesture_transition), (Some((1.0, 2.0)), Some(G::End)), "the move goes ahead of the end");
        assert!(!c.is_gesture_active() && c.release_pointer(true).is_none());
    }
}
