//! The desktop as a hardware-encodable picture, drawn by the WM itself while a viewer watches.
//!
//! `DeskCapture` is the main window's body. With no capture wanted it draws its children as any
//! view does. For texture capture (`CaptureState::want`) its frame is two passes chained so
//! that their parent links are also their execution order and their repaint propagation:
//!
//! ```text
//! window pass   C as one quad, then the window's cursor list (LAST tier)
//!  └ picture    w/4 x 3h/2 shared BGRA8: NV12 packed (makepad_video's nv12_picture layout):
//!     │         rows 0..h four luma samples per texel (DrawNv12Luma), rows h..3h/2
//!     │         U0 V0 U1 V1 per texel, 2x2 averages of C (DrawNv12Chroma); for 4:4:4
//!     │         (`Want::full_chroma`) w/4 x 3h: each chroma row the U V pairs of every pixel
//!     │         of one source row, over two texture rows
//!     └ C       the whole desktop, every overlay and popup of it (nested), no cursor
//! ```
//!
//! C repaints when the desktop changes, which repaints the picture (`CaptureState::painted`):
//! the WM then hands the picture texture, with the fence of the frame that rendered it, to its
//! stream encoder. There are two picture textures, drawn in turn: a picture is never drawn into
//! a texture the encoder still reads (`CaptureState::in_flight`; one texture drawn over while it
//! was encoded sent torn pictures, the game window half of one frame and half of the next).
//! While a viewer is behind (`CaptureState::hold`) or the encoder still reads the texture that
//! is next, the frame draws C alone and the picture is owed, as when it is too soon.
//! A cursor move repaints only the window pass. On MakepadOS the encoder reads that pass
//! directly from scanout, so its cursor-only repaints need a picture too. Colour is BT.709
//! limited range.

use crate::window_frame::WindowFrame;
pub use makepad_desk_link::tile_plan::TilePlan;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use makepad_widgets::makepad_draw::render_target::RenderTarget;
#[cfg(not(makepad_os))]
use makepad_widgets::makepad_draw::render_target::RenderTargetFormat;
use makepad_widgets::*;
use makepad_widgets::makepad_draw::shader::draw_nv12_pack::{DrawNv12Chroma, DrawNv12Luma};

script_mod! {
    use mod.prelude.widgets_internal.*
    use mod.shader.*

    mod.widgets.DeskCaptureBase = #(DeskCapture::register_widget(vm))
    mod.widgets.DeskCapture = set_type_default() do mod.widgets.DeskCaptureBase {
        width: Fill height: Fill flow: Overlay
        draw_frame +: {
            image: texture_2d(float)
            pixel: fn() { return self.image.sample(self.pos) }
        }
        draw_luma +: {}
        draw_chroma +: {}
    }
}

/// What the WM wants captured: the streamed screen's rect in desktop pixels and the picture
/// size (that rect's size, w % 4 == 0, h % 2 == 0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Want {
    pub screen_px: [u32; 4],
    pub stream: [u32; 2],
    /// 4:4:4: chroma at every pixel (the picture is w/4 x 3h).
    pub full_chroma: bool,
    /// The encoder's tiles: each column's chroma rows are packed within the column (4:4:4: a
    /// column's chroma row is its own two texture rows), so every tile is one texel rectangle.
    pub plan: TilePlan,
    /// H.265 (else H.264), and the encoder's best pictures per bit (else its fastest): the
    /// encoder's, the capture is the same.
    pub hevc: bool,
    pub sharp: bool,
}

/// Shared between the WM's Desk Link (writes `want`) and the `DeskCapture` widget (draws it):
/// a Cx global.
#[derive(Default)]
pub struct CaptureState {
    pub want: Option<Want>,
    frame: Option<WindowFrame>,
    /// The two picture textures, drawn in turn: `next` is drawn next, the other holds the last
    /// picture.
    pictures: [Option<RenderTarget>; 2],
    next: usize,
    /// Draws made with the current target.
    pub drawn: u64,
    /// Frames whose picture was held back (too soon after the last one), for the timeline.
    pub held: u64,
    /// The picture drawn in the frame being made (its texture's encoder hold): once the frame
    /// is submitted, it goes to the encoder with it.
    pub painted: Option<InFlight>,
    /// Ask the WM to check for a picture right after the frame is submitted.
    pub signal: Option<SignalToUI>,
    /// Repaint count before the requested direct scanout. Cursor and body share one request.
    #[cfg(any(makepad_os, test))]
    scanout_pending: Option<u64>,
    /// The desktop as the window draws it: its size in device pixels and the dpi factor.
    pub desktop_px: [u32; 2],
    pub dpi: f64,
    /// The desktop size `want` was chosen for. A direct scanout of another size (a virtual
    /// display that just followed its viewer) is not the picture the encoder was asked for.
    #[cfg(any(makepad_os, test))]
    pub(super) want_desktop: [u32; 2],
    /// Pacing: one picture per `interval` s, of the desktop frame nearest each beat. A desktop
    /// change drawn sooner draws C alone and leaves the picture `owed`. When due, the WM redraws
    /// or uses the latest scanout.
    interval: f64,
    /// Half a frame of the streamed screen: how early before its beat a frame is its picture.
    slack: f64,
    /// The next picture's beat.
    due: f64,
    pub owed: bool,
    /// A viewer is behind on pictures (its socket backlog): pictures are held back, the
    /// capture itself stays (its texture, the encoder's registration, no new key frame).
    pub hold: bool,
    /// Per picture texture: pictures of it not encoded yet (each an `InFlight`, which the encoder
    /// drops once its GPU reads are done). A texture is drawn only at 0, so the encoder never
    /// reads a picture being drawn over, and an encoder slower than the capture never queues
    /// pictures (each one it takes shows the desktop as it is now).
    pub in_flight: [Arc<AtomicUsize>; 2],
    /// Frames held back for `hold` or `in_flight` (a subset of `held`), for the timeline.
    pub held_behind: u64,
    /// Of those, the ones held only because the encoder still read the next texture (no viewer
    /// behind): the adaptive rate's encoder-bound count.
    pub held_encoder: u64,
}

/// Direct scanout tracks outstanding pictures, not ownership of the desktop's two capture
/// textures: the one or two (pipelined) the encoder has started, and the one waiting for it.
/// A single encoder keeps two at most: a new picture replaces the waiting one
/// (`encode::queue_job`), so the third place is only the newcomer's.
#[cfg(any(makepad_os, test))]
fn scanout_has_room(in_flight: &[Arc<AtomicUsize>; 2]) -> bool {
    let count = in_flight.iter().map(|n| n.load(Ordering::Acquire)).sum::<usize>();
    count < 3
}

/// A picture of one texture not encoded yet: the texture is not drawn over while one lives.
pub struct InFlight(Arc<AtomicUsize>);

impl InFlight {
    pub fn new(count: &Arc<AtomicUsize>) -> InFlight {
        count.fetch_add(1, Ordering::AcqRel);
        InFlight(count.clone())
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl CaptureState {
    /// Pictures at `fps` from a screen drawn `refresh` times a second (None: as often).
    pub(super) fn pace(&mut self, fps: u32, refresh: Option<f64>) {
        let fps = fps as f64;
        let refresh = refresh.unwrap_or(fps);
        // A stream at (a whole fraction of) the refresh keeps the screen's own clock, 59.94 Hz
        // for 60: no picture is skipped or doubled as two clocks drift apart.
        let every = (refresh / fps).round().max(1.0);
        let locked = (refresh / fps / every - 1.0).abs() < 0.01;
        self.interval = if locked { every / refresh } else { 1.0 / fps };
        self.slack = 0.5 / refresh.max(fps);
    }

    /// The next picture's beat is still more than half a desktop frame away.
    pub(super) fn too_soon(&self, now: f64) -> bool {
        now < self.due - self.slack
    }

    /// A picture is taken: the next is due one interval after this one's beat, so the rate holds
    /// whatever the desktop draws at. The beat follows the frames slowly (frame times jitter
    /// around the display's clock), and starts anew after a pause.
    fn took(&mut self, now: f64) {
        let off = now - self.due;
        let beat = if off >= -self.slack && off < self.interval { self.due + off / 64.0 } else { now };
        self.due = beat + self.interval;
    }

    /// The desktop was last drawn at the size `want` was chosen for (its points times a
    /// fractional dpi may round a pixel off).
    #[cfg(any(makepad_os, test))]
    pub(super) fn at_wanted_size(&self) -> bool {
        self.desktop_px.iter().zip(self.want_desktop).all(|(drawn, wanted)| drawn.abs_diff(wanted) <= 1)
    }

    /// The encoder has had a scanout of the size it is open for: a refinement may read it again.
    #[cfg(makepad_os)]
    pub(super) fn has_scanout(&self) -> bool {
        self.drawn > 0 && self.at_wanted_size()
    }

    /// An idle desktop already has a scanout. A new decoder needs that picture
    /// even when the next frame beat has no passes to repaint.
    #[cfg(any(makepad_os, test))]
    pub(super) fn request_scanout_keyframe(&mut self, repaint: u64) {
        if self.want.is_some() {
            self.owed = true;
            self.request_scanout(repaint);
        }
    }

    /// Called during NextFrame for cursor motion and during draw_walk for body updates.
    /// The signal runs after the window pass has been built, when its fence can be taken.
    #[cfg(any(makepad_os, test))]
    pub(super) fn request_scanout(&mut self, repaint: u64) {
        if self.want.is_some() && self.scanout_pending.is_none() {
            self.scanout_pending = Some(repaint);
            if let Some(signal) = &self.signal {
                signal.set();
            }
        }
    }

    #[cfg(any(makepad_os, test))]
    pub(super) fn capture_scanout(&mut self, repaint: u64, now: f64) {
        let Some(before) = self.scanout_pending.take() else { return };
        let changed = repaint != before;
        if self.want.is_none() || (!changed && !self.owed) {
            return;
        }
        if !self.at_wanted_size() {
            self.owed = true;
            return;
        }
        let behind = self.hold || !scanout_has_room(&self.in_flight);
        if self.drawn > 0 && (behind || self.too_soon(now)) {
            self.owed = true;
            // A retry can use the latest scanout without redrawing: only repaints are counted.
            if changed {
                self.held += 1;
                self.held_behind += behind as u64;
                self.held_encoder += (behind && !self.hold) as u64;
            }
            return;
        }
        self.took(now);
        self.owed = false;
        self.painted = Some(InFlight::new(&self.in_flight[self.next]));
        self.next = 1 - self.next;
        self.drawn += 1;
    }

    /// Nothing of the desktop is on its way to the viewers: no picture waits for its GPU frame or
    /// its encode, and none is still to be taken.
    pub(super) fn settled(&self) -> bool {
        #[cfg(any(makepad_os, test))]
        if self.scanout_pending.is_some() {
            return false;
        }
        !self.owed && self.painted.is_none() && self.in_flight.iter().all(|n| n.load(Ordering::Acquire) == 0)
    }

    /// The texture of the last picture (shared, for the encoder).
    pub fn picture(&self) -> Option<Texture> {
        Some(self.pictures[1 - self.next].as_ref()?.texture.clone())
    }

    /// A hold of the last picture's texture, for another job that reads it (a refinement).
    pub fn hold_last(&self) -> InFlight {
        InFlight::new(&self.in_flight[1 - self.next])
    }

    /// No capture: give the targets' memory back.
    pub fn release(&mut self, cx: &mut Cx) {
        if let Some(frame) = self.frame.take() {
            frame.forget(cx);
        }
        for slot in &mut self.pictures {
            if let Some(t) = slot.as_mut() {
                t.release(cx);
            }
            *slot = None;
        }
        self.drawn = 0;
        self.painted = None;
        #[cfg(any(makepad_os, test))]
        {
            self.scanout_pending = None;
            self.owed = false;
        }
    }
}

#[derive(Script, ScriptHook, Widget)]
pub struct DeskCapture {
    #[deref]
    view: View,
    #[live]
    draw_frame: DrawQuad,
    #[live]
    draw_luma: DrawNv12Luma,
    #[live]
    draw_chroma: DrawNv12Chroma,
}

impl Widget for DeskCapture {
    fn handle_event(&mut self, cx: &mut Cx, event: &Event, scope: &mut Scope) {
        self.view.handle_event(cx, event, scope);
    }

    fn draw_walk(&mut self, cx: &mut Cx2d, scope: &mut Scope, walk: Walk) -> DrawStep {
        let dpi = cx.current_dpi_factor();
        let root = cx.owning_window_or_root_pass_size();
        let mut st = std::mem::take(cx.global::<CaptureState>());
        st.dpi = dpi;
        st.desktop_px = [(root.x * dpi).round() as u32, (root.y * dpi).round() as u32];
        let Some(want) = st.want else {
            *cx.global::<CaptureState>() = st;
            return self.view.draw_walk(cx, scope, walk);
        };
        #[cfg(makepad_os)]
        {
            let _ = want;
            st.request_scanout(cx.repaint_id());
            *cx.global::<CaptureState>() = st;
            return self.view.draw_walk(cx, scope, walk);
        }
        #[cfg(not(makepad_os))]
        {
        let rect = cx.walk_turtle(walk);
        let [w, h] = want.stream;
        let clear = vec4(0.0, 0.0, 0.0, 0.0);
        let slot = st.next;
        let mut picture = st.pictures[slot].take().unwrap_or_else(|| RenderTarget::new(cx, if slot == 0 { "wm_desk_link_picture_0" } else { "wm_desk_link_picture_1" }));
        let mut frame = st.frame.take().unwrap_or_else(|| WindowFrame::new_with_name(cx, "wm_desk_link"));
        // shared (another GPU user reads it by its handle) and kept between pictures
        let chroma_rows = if want.full_chroma { h * 2 } else { h / 2 };
        let resized = picture.ensure(cx, (w / 4, h + chroma_rows), RenderTargetFormat::SharedBgra8);
        if resized {
            st.drawn = 0;
        }
        let extent = vec2(st.desktop_px[0].max(1) as f32, st.desktop_px[1].max(1) as f32);
        let source = vec4(want.screen_px[0] as f32, want.screen_px[1] as f32, w as f32, h as f32);

        let now = cx.seconds_since_app_start();
        // the first picture is drawn whatever is behind (nothing is encoded before it)
        let behind = !resized && st.drawn > 0 && (st.hold || st.in_flight[slot].load(Ordering::Acquire) > 0);
        let hold = behind || !resized && st.drawn > 0 && st.too_soon(now);
        if hold {
            // too soon for a picture: the desktop alone, C a child of the window pass
            frame.begin(cx, Rect { pos: dvec2(0.0, 0.0), size: root });
            while self.view.draw_walk(cx, scope, Walk::fill()).is_step() {}
            frame.end(cx);
            self.draw_frame.draw_vars.set_texture(0, frame.texture());
            self.draw_frame.draw_abs(cx, rect);
            st.frame = Some(frame);
            st.pictures[slot] = Some(picture);
            st.owed = true;
            st.held += 1;
            st.held_behind += behind as u64;
            st.held_encoder += (behind && !st.hold) as u64;
            *cx.global::<CaptureState>() = st;
            return DrawStep::done();
        }
        st.took(now);
        st.owed = false;
        picture.begin(cx, clear);
        frame.begin(cx, Rect { pos: dvec2(0.0, 0.0), size: root });
        while self.view.draw_walk(cx, scope, Walk::fill()).is_step() {}
        frame.end(cx);
        self.draw_luma.draw_vars.set_texture(0, frame.texture());
        self.draw_luma.source = source;
        self.draw_luma.extent = extent;
        self.draw_luma.draw_abs(cx, Rect { pos: dvec2(0.0, 0.0), size: dvec2((w / 4) as f64, h as f64) });
        self.draw_chroma.draw_vars.set_texture(0, frame.texture());
        self.draw_chroma.extent = extent;
        self.draw_chroma.full = if want.full_chroma { 1.0 } else { 0.0 };
        // one draw per tile column: its chroma rows within its own texels
        for (x0, cw) in TilePlan::columns(w, want.plan.cols) {
            self.draw_chroma.source = vec4(source.x + x0 as f32, source.y, cw as f32, h as f32);
            self.draw_chroma.draw_abs(cx, Rect { pos: dvec2((x0 / 4) as f64, h as f64), size: dvec2((cw / 4) as f64, chroma_rows as f64) });
        }
        picture.end(cx);

        self.draw_frame.draw_vars.set_texture(0, frame.texture());
        self.draw_frame.draw_abs(cx, rect);
        st.frame = Some(frame);
        st.pictures[slot] = Some(picture);
        st.next = 1 - slot;
        st.drawn += 1;
        st.painted = Some(InFlight::new(&st.in_flight[slot]));
        if let Some(signal) = &st.signal {
            signal.set();
        }
        *cx.global::<CaptureState>() = st;
        DrawStep::done()
        }
    }
}

#[cfg(test)]
mod tests {
    use makepad_widgets::*;

    fn scanout() -> super::CaptureState {
        let mut st = super::CaptureState::default();
        st.want = Some(super::Want {
            screen_px: [0, 0, 640, 480], stream: [640, 480], full_chroma: false,
            plan: super::TilePlan::WHOLE, hevc: false, sharp: false,
        });
        st
    }

    #[test]
    fn keyframe_delivers_the_idle_scanout_on_first_watch_and_resume() {
        let mut st = scanout();
        st.request_scanout_keyframe(7);
        st.capture_scanout(7, 1.0); // first watcher, no pass or cursor update
        assert!(st.painted.take().is_some());
        assert!(!st.owed);

        st.hold = true;
        st.request_scanout_keyframe(7); // resumed viewer
        st.request_scanout_keyframe(7); // explicit request in the same beat
        st.capture_scanout(7, 2.0);
        assert!(st.owed && st.painted.is_none());
        st.hold = false;
        st.request_scanout(7);
        st.capture_scanout(7, 2.1);
        assert!(st.painted.take().is_some());
        assert_eq!((st.drawn, st.held, st.owed), (2, 0, false));

        st.want = None;
        st.request_scanout_keyframe(7);
        st.capture_scanout(7, 3.0);
        assert!(st.painted.is_none() && !st.owed);
    }

    #[test]
    fn cursor_scanout_captures_one_picture_per_repaint_even_with_a_body_draw() {
        let mut st = scanout();
        st.request_scanout(1); // cursor alone, no draw_walk
        assert!(st.painted.is_none());
        st.capture_scanout(2, 1.0);
        assert!(st.painted.take().is_some());
        st.request_scanout(2); // cursor and body in the same beat
        st.request_scanout(2);
        st.capture_scanout(3, 1.1);
        assert!(st.painted.take().is_some());
        st.capture_scanout(3, 1.2); // unrelated signal
        st.request_scanout(3);
        st.capture_scanout(3, 1.3); // no pass repainted
        assert_eq!((st.drawn, st.held, st.owed), (2, 0, false));
        assert!(st.painted.is_none());
    }

    #[test]
    fn last_cursor_scanout_waits_for_pacing_and_pressure_without_another_repaint() {
        let mut st = scanout();
        st.pace(10, Some(20.0));
        st.request_scanout(1);
        st.capture_scanout(2, 1.0);
        let first = st.painted.take().unwrap();
        st.request_scanout(2);
        st.capture_scanout(3, 1.01);
        assert_eq!((st.drawn, st.held, st.owed), (1, 1, true));
        st.request_scanout(3);
        st.capture_scanout(3, 1.02);
        assert_eq!((st.drawn, st.held), (1, 1), "a retry is no new frame");
        st.hold = true;
        st.request_scanout(3);
        st.capture_scanout(3, 1.2);
        assert!(st.owed && st.painted.is_none());
        st.hold = false;
        let busy = [st.hold_last(), st.hold_last()];
        st.request_scanout(3);
        st.capture_scanout(3, 1.3);
        assert!(st.owed && st.painted.is_none());
        drop(first);
        st.request_scanout(3);
        st.capture_scanout(3, 1.4);
        assert!(st.painted.is_some());
        assert_eq!((st.drawn, st.held, st.owed), (2, 1, false));
        drop(busy);
    }

    #[test]
    fn scanout_keeps_both_gpu_frames_while_encoding_the_previous_one() {
        use super::{scanout_has_room, InFlight};
        let holds = <[_; 2]>::default();
        let encoding = InFlight::new(&holds[0]);
        let gpu = InFlight::new(&holds[1]);
        assert!(scanout_has_room(&holds));
        let queued = InFlight::new(&holds[0]);
        assert!(!scanout_has_room(&holds));
        drop(encoding);
        assert!(scanout_has_room(&holds));
        drop((gpu, queued));
        assert!(scanout_has_room(&holds));
    }

    /// A resized virtual display: the stream's new size and the desktop's new drawing come in
    /// either order, and the first picture of the stream is one of the new size.
    #[test]
    fn a_resized_desktop_is_captured_only_at_the_size_the_stream_has() {
        for (from, to) in [([1920, 1080], [2560, 1440]), ([2560, 1440], [1920, 1080])] {
            let mut st = scanout();
            (st.desktop_px, st.want_desktop) = (from, from);
            st.request_scanout_keyframe(1);
            st.capture_scanout(2, 1.0);
            assert!(st.painted.take().is_some());

            // the stream first (the displays changed, the window's size follows)
            (st.want_desktop, st.drawn) = (to, 0);
            st.request_scanout_keyframe(2);
            st.capture_scanout(2, 1.1);
            assert!(st.owed && st.painted.is_none(), "the old size is still on the scanout");
            st.desktop_px = to;
            st.request_scanout(2);
            st.capture_scanout(3, 1.2);
            assert!(st.painted.take().is_some() && !st.owed);
            assert_eq!((st.drawn, st.held), (1, 0));

            // the desktop first: its new size waits for the stream to follow
            st.desktop_px = from;
            st.request_scanout(3);
            st.capture_scanout(4, 1.3);
            assert!(st.owed && st.painted.is_none());
            st.want_desktop = from;
            st.request_scanout(4);
            st.capture_scanout(4, 1.4); // no repaint needed: the scanout has that size by now
            assert!(st.painted.take().is_some() && !st.owed);
        }
    }

    /// The pictures of `frames` desktop frames drawn `drawn` times a second, each up to `jitter`
    /// of a frame early or late, on a screen of `refresh` Hz streamed at `fps`.
    fn pictures(drawn: f64, refresh: Option<f64>, fps: u32, frames: u32, jitter: f64) -> u32 {
        let mut st = scanout();
        st.pace(fps, refresh);
        (0..frames).filter(|&n| {
            let at = 1.0 + (n as f64 + [0.0, jitter, -jitter][n as usize % 3]) / drawn;
            st.request_scanout(n as u64);
            st.capture_scanout(n as u64 + 1, at);
            st.painted.take().is_some()
        }).count() as u32
    }

    /// A second of a desktop that changes every frame, at the rates monitors and viewers have.
    #[test]
    fn pictures_keep_the_stream_rate_up_to_240_hz() {
        for (refresh, fps) in [(60, 60), (75, 60), (120, 60), (120, 120), (144, 60), (240, 60), (240, 120), (240, 240)] {
            assert_eq!(pictures(refresh as f64, Some(refresh as f64), fps, refresh, 0.05), fps, "{fps} a second of a {refresh} Hz desktop");
        }
    }

    /// A desktop drawn faster than its screen's refresh still streams at the stream's rate.
    #[test]
    fn a_desktop_drawn_faster_than_its_screen_is_paced_to_the_stream() {
        for drawn in [91, 100, 120] {
            let ten_seconds = pictures(drawn as f64, Some(60.0), 60, drawn * 10, 0.05);
            assert!((600..=606).contains(&ten_seconds), "{ten_seconds} pictures of 10 s at {drawn} a second");
        }
    }

    /// Ten minutes at a monitor's true rate, with frames up to a fifth of a refresh off.
    #[test]
    fn every_vsync_frame_of_a_60_hz_screen_is_a_picture() {
        for hz in [59.94, 59.993, 60.0, 60.05] {
            assert_eq!(pictures(hz, Some(hz), 60, 36_000, 0.2), 36_000, "{hz} Hz");
        }
    }

    /// The capture shaders compile on every backend: a shader that does not draws nothing, and
    /// the stream carries zero chroma (a green picture) with no error anywhere else.
    #[test]
    fn capture_shaders_compile_on_every_backend() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        cx.with_vm(|vm| {
            makepad_widgets::script_mod(vm);
            super::script_mod(vm);
            for (name, backend, value) in [
                ("luma", "metal", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Luma, "metal", false)})),
                ("luma", "hlsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Luma, "hlsl", false)})),
                ("luma", "glsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Luma, "glsl", false)})),
                ("luma", "wgsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Luma, "wgsl", false)})),
                ("chroma", "metal", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Chroma, "metal", false)})),
                ("chroma", "hlsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Chroma, "hlsl", false)})),
                ("chroma", "glsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Chroma, "glsl", false)})),
                ("chroma", "wgsl", script_eval!(vm, {mod.shader.test_compile_draw_source(mod.draw.DrawNv12Chroma, "wgsl", false)})),
            ] {
                let text = vm.heap().string_with(value, |_heap, text| text.to_string()).expect("the compiler answers with source");
                assert!(!text.starts_with("ERRORS"), "{name} on {backend} did not compile: {text}");
            }
        });
    }
}
