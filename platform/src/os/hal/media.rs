//! The media half of the HAL client: video and audio-file playback. The ops become the media
//! commands of `makepad-hal` (`VideoPrepare`, `VideoControl`); what the HAL's media module
//! learns (prepared, a new frame, ranges, errors) arrives as events and becomes the `Event`s
//! the Video widget already handles. The picture is not in Cx's hands: the HAL fills the
//! textures the prepare names.

use crate::{
    audio::{AudioBuffer, AudioDeviceDesc, AudioDeviceId, AudioDeviceType, AudioDevicesEvent, AudioInfo, AudioInputFn, AudioOutputFn, AudioTime},
    cx::Cx,
    event::{
        video_playback::*, Event,
    },
    makepad_live_id::LiveId,
    event::{LocationErrorEvent, LocationUpdateEvent},
    midi::{MidiData, MidiPortDesc, MidiPortId, MidiPortType, MidiPortsEvent},
    permission::{Permission, PermissionResult, PermissionStatus},
    texture::{Texture, TextureFormat, TextureId},
    video_file::PicturePlane,
};
use makepad_hal::{media, HalEvent, Id};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
use crate::{
    event::game_input::{PressLatch, ForceTarget, GameInputConnectedEvent, GameInputForce, GameInputInfo, GameInputOutput, GameInputState, GamepadHapticCapabilities, GamepadHapticPulse, GamepadState, JoystickExtras, JoystickState, WheelState},
    game_input::CxGameInputApi,
    makepad_math::Vec2,
};
#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
use makepad_hal::media::{game, game_output};

/// A stream's pictures that may wait for the GPU before the stream takes no more. Two frames
/// are in flight at most and one recording may still name the picture it shows, so a GPU that
/// completes its frames never holds this many.
const PICTURES_BEHIND: usize = 4;

/// One stream's pictures on the GPU. A picture is imported when the stream shows it and
/// nothing is kept between pictures, so its surface is the decoder's again as soon as the GPU
/// is done with it and the decoder cycles through its own few.
///
/// A picture that leaves the stream (the next one, [`Self::clear`], the stream's end) goes back
/// at once when no recording sampled it. One a recording sampled ([`Self::mark_drawn`]) waits
/// on the Cx, which outlives the stream and its window, until no recording names its textures
/// and the GPU has completed every frame submitted while one did
/// ([`Cx::poll_picture_retirement`]). Nothing else releases it: not a full queue, a closed
/// window or a stalled GPU. A stream whose GPU has fallen behind takes no new picture instead
/// ([`Self::admits`]); what was never shown stays the decoder's.
#[derive(Default)]
pub struct PictureImports {
    shown: Option<ShownPicture>,
    /// This stream's pictures that wait for the GPU.
    retiring: Rc<Cell<usize>>,
    held_back: Cell<bool>,
}

struct ShownPicture {
    textures: [Option<Texture>; 2],
    hold: Option<Box<dyn Any>>,
    drawn: Cell<bool>,
    queue: PictureRetirement,
}

impl PictureImports {
    /// The stream's picture leaves it: its format or pool changed, or it ended.
    pub fn clear(&mut self) {
        let Some(shown) = self.shown.take() else { return };
        // No recording sampled it, so no frame can read it.
        if !shown.drawn.get() { return; }
        shown.queue.0.borrow_mut().push(RetiredPicture {
            textures: shown.textures,
            _hold: shown.hold,
            receipt: None,
            _stream: Waiting::new(&self.retiring),
        });
    }

    /// One plane of the picture `handle` as a texture over its memory, imported now.
    pub fn plane(&mut self, cx: &mut Cx, handle: u64, plane: PicturePlane) -> Texture {
        cx.import_picture_plane(handle, plane)
    }

    /// Whether the stream may show another picture. While `PICTURES_BEHIND` of its pictures
    /// wait for frames the GPU has not completed it may not: the caller keeps the picture it
    /// shows and gives the new one back to its decoder unimported.
    pub fn admits(&self, cx: &mut Cx) -> bool {
        if self.retiring.get() >= PICTURES_BEHIND { cx.poll_picture_retirement(); }
        let behind = self.retiring.get() >= PICTURES_BEHIND;
        if behind != self.held_back.replace(behind) {
            if behind {
                crate::log!("video: the GPU has not completed the frames of {} pictures; the stream keeps its picture until it does", self.retiring.get());
            } else {
                crate::log!("video: the GPU caught up; the stream shows new pictures again");
            }
        }
        !behind
    }

    /// The stream shows a picture: the textures over its memory (none for pixels copied into a
    /// texture of the caller's) and what keeps that memory the picture's (`hold`: the decoded
    /// picture, kept from its decoder). Each texture belongs to this picture alone. The
    /// picture shown before leaves.
    pub fn show(&mut self, cx: &mut Cx, textures: [Option<Texture>; 2], hold: Option<Box<dyn Any>>) {
        self.clear();
        cx.poll_picture_retirement();
        self.shown = Some(ShownPicture { textures, hold, drawn: Cell::new(false), queue: cx.global::<PictureRetirement>().clone() });
    }

    /// A recording samples the shown picture: frames submitted from now on may read it.
    pub fn mark_drawn(&self) {
        if let Some(shown) = &self.shown { shown.drawn.set(true); }
    }

    /// This stream's pictures that wait for the GPU.
    pub fn retiring(&self) -> usize {
        self.retiring.get()
    }
}

impl Drop for PictureImports {
    fn drop(&mut self) {
        self.clear();
    }
}

/// The pictures of a Cx that left their streams while a recording named them or a submitted
/// frame could still read them.
#[derive(Clone, Default)]
struct PictureRetirement(Rc<RefCell<Vec<RetiredPicture>>>);

struct RetiredPicture {
    textures: [Option<Texture>; 2],
    _hold: Option<Box<dyn Any>>,
    /// The last submitted serial, read once no recording held a texture: no later frame can
    /// read the picture, and every frame that could has this serial or an earlier one.
    receipt: Option<u64>,
    _stream: Waiting,
}

/// One picture in its stream's count of waiting ones.
struct Waiting(Rc<Cell<usize>>);

impl Waiting {
    fn new(count: &Rc<Cell<usize>>) -> Self {
        count.set(count.get() + 1);
        Self(count.clone())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl PictureRetirement {
    /// Gives the pictures whose receipt is at or below `completed` back; how many still wait.
    fn release(&self, submitted: u64, completed: u64) -> usize {
        let mut done = Vec::new();
        let waiting = {
            let mut waiting = self.0.borrow_mut();
            let mut next = 0;
            while next < waiting.len() {
                let picture = &mut waiting[next];
                // A draw call holds the textures it samples: only this queue does now.
                if picture.receipt.is_none() && picture.textures.iter().flatten().all(|texture| texture.readers() == 1) {
                    picture.receipt = Some(submitted);
                }
                if picture.receipt.is_some_and(|receipt| receipt <= completed) {
                    done.push(waiting.swap_remove(next));
                } else {
                    next += 1;
                }
            }
            waiting.len()
        };
        // A hold may run its decoder's code: outside the queue's borrow.
        drop(done);
        waiting
    }
}

impl Cx {
    /// Gives the pictures that left their streams back to their decoders once the GPU has
    /// completed every frame that could read them (`DeviceReset` completes the frames the lost
    /// device dropped). Never waits. Returns how many still wait: poll again on a later beat
    /// while any do, also when nothing repaints.
    pub fn poll_picture_retirement(&mut self) -> usize {
        if !self.has_global::<PictureRetirement>() { return 0; }
        let queue = self.get_global::<PictureRetirement>().clone();
        if queue.0.borrow().is_empty() { return 0; }
        let submitted = self.frame_submission_serial();
        let completed = self.frame_completion_serial();
        queue.release(submitted, completed)
    }
}

#[cfg(test)]
mod picture_tests {
    use super::*;
    use std::collections::VecDeque;

    /// What the model's decoder and GPU see.
    #[derive(Default)]
    struct World {
        /// The completed serial the decoder goes by when a picture comes back.
        completed: Cell<u64>,
        /// The decoder's free surfaces: it takes the one given back last.
        free: RefCell<Vec<u64>>,
        surfaces: Cell<u64>,
        returned: Cell<usize>,
        /// Pictures that came back while a submitted frame that read them was not done.
        premature: Cell<usize>,
    }

    /// A decoded picture, kept from its decoder: dropping it frees its surface for the next.
    struct Lease {
        handle: u64,
        /// The last submitted frame that read the picture.
        read_by: Rc<Cell<u64>>,
        world: Rc<World>,
    }

    impl Drop for Lease {
        fn drop(&mut self) {
            if self.read_by.get() > self.world.completed.get() {
                self.world.premature.set(self.world.premature.get() + 1);
            }
            self.world.returned.set(self.world.returned.get() + 1);
            self.world.free.borrow_mut().push(self.handle);
        }
    }

    /// A `<video>` as its store and painter run it.
    #[derive(Default)]
    struct Stream {
        imports: PictureImports,
        /// The store's frame: its planes and its read marker.
        shown: Option<([Texture; 2], Rc<Cell<u64>>)>,
        /// The planes the recorded quad's draw call holds, with their picture's read marker.
        recording: Option<([Texture; 2], Rc<Cell<u64>>)>,
        refused: usize,
    }

    impl Stream {
        /// The decoder's next picture arrives; false when the stream took none.
        fn present(&mut self, cx: &mut Cx, world: &Rc<World>) -> bool {
            let reused = world.free.borrow_mut().pop();
            let handle = reused.unwrap_or_else(|| {
                world.surfaces.set(world.surfaces.get() + 1);
                world.surfaces.get()
            });
            if !self.imports.admits(cx) {
                world.free.borrow_mut().push(handle);
                self.refused += 1;
                return false;
            }
            let planes = [PicturePlane::Luma, PicturePlane::Chroma].map(|plane| self.imports.plane(cx, handle, plane));
            let read_by = Rc::new(Cell::new(0));
            let lease = Lease { handle, read_by: read_by.clone(), world: world.clone() };
            // The store lets go of the frame it showed as it takes the new one.
            self.shown = None;
            self.imports.show(cx, planes.clone().map(Some), Some(Box::new(lease)));
            self.shown = Some((planes, read_by));
            true
        }

        /// The painter binds the shown picture into its recorded quad.
        fn draw(&mut self) {
            self.imports.mark_drawn();
            self.recording = self.shown.clone();
        }
    }

    /// The frame goes to the GPU: it reads what each recording names now.
    fn submit(cx: &mut Cx, streams: &[&Stream]) -> u64 {
        let serial = cx.textures.1.serials.submit();
        for stream in streams {
            if let Some((_, read_by)) = &stream.recording { read_by.set(serial); }
        }
        serial
    }

    fn complete(cx: &mut Cx, world: &World, serial: u64) {
        cx.textures.1.serials.complete(serial);
        world.completed.set(cx.frame_completed_serial());
    }

    fn waiting_textures(cx: &mut Cx) -> usize {
        cx.global::<PictureRetirement>().0.borrow().iter().map(|picture| picture.textures.iter().flatten().count()).sum()
    }

    #[test]
    fn imports_keep_nothing_between_pictures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let mut imports = PictureImports::default();
        let mut seen = std::collections::HashSet::new();
        for handle in 0..100u64 {
            let luma = imports.plane(&mut cx, handle % 8, PicturePlane::Luma);
            assert_eq!(luma.readers(), 1, "the stream kept a plane of surface {}", handle % 8);
            assert!(seen.insert(luma.texture_id()), "a returning surface got an earlier texture");
            imports.show(&mut cx, [Some(luma.clone()), None], None);
            imports.show(&mut cx, [None, None], None);
            assert_eq!(luma.readers(), 1, "a picture no recording sampled outlived its presentation");
        }
        assert_eq!((imports.retiring(), cx.poll_picture_retirement()), (0, 0));
    }

    #[test]
    fn five_thousand_frames_on_reused_surfaces_stay_within_a_few_textures() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let world = Rc::new(World::default());
        let mut stream = Stream::default();
        let (mut most, mut most_waiting) = (0, 0);
        for beat in 0..5000u64 {
            assert!(stream.present(&mut cx, &world));
            // Every seventh beat the page is not painted: the quad keeps the picture before.
            if beat % 7 != 6 { stream.draw(); }
            let serial = submit(&mut cx, &[&stream]);
            // Two frames are in flight.
            complete(&mut cx, &world, serial.saturating_sub(2));
            cx.poll_picture_retirement();
            most = most.max(2 + waiting_textures(&mut cx));
            most_waiting = most_waiting.max(stream.imports.retiring());
            assert_eq!(world.premature.get(), 0, "beat {beat}: a picture left before the frame that read it was done");
        }
        assert!(most <= 16, "{most} textures alive at once");
        assert!(most_waiting < PICTURES_BEHIND && stream.refused == 0, "a GPU two frames behind held the stream back");
        assert!(world.surfaces.get() <= 6, "the decoder needed {} surfaces", world.surfaces.get());
        assert!(world.returned.get() >= 4990, "only {} pictures went back to the decoder", world.returned.get());
    }

    #[test]
    fn a_picture_a_recording_names_outlives_the_frames_already_completed() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let world = Rc::new(World::default());
        let mut stream = Stream::default();
        for _ in 0..41 { submit(&mut cx, &[]); }
        complete(&mut cx, &world, 41);
        // Picture A is recorded while 41 is the last submitted serial; B replaces it.
        stream.present(&mut cx, &world);
        stream.draw();
        stream.present(&mut cx, &world);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (1, 0), "serial 41 released a picture recorded after it");
        // Submission 42 still reads A, and so may any later one until the quad is bound again.
        assert_eq!(submit(&mut cx, &[&stream]), 42);
        complete(&mut cx, &world, 42);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (1, 0), "a picture its recording still names left");
        stream.draw();
        assert_eq!(submit(&mut cx, &[&stream]), 43);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (1, 0), "a picture left before its receipt completed");
        complete(&mut cx, &world, 43);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get(), world.premature.get()), (0, 1, 0));
    }

    #[test]
    fn a_gpu_twenty_frames_behind_releases_nothing_early_and_everything_when_it_catches_up() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let world = Rc::new(World::default());
        let mut stream = Stream::default();
        let mut shown = 0;
        for beat in 0..20 {
            if stream.present(&mut cx, &world) {
                shown += 1;
                stream.draw();
            }
            assert_eq!(submit(&mut cx, &[&stream]), beat + 1);
            cx.poll_picture_retirement();
            assert_eq!(world.returned.get(), 0, "beat {beat}: a picture left while no frame had completed");
        }
        // The stream took no picture past the ones the GPU could still be reading.
        assert_eq!((shown, stream.refused, stream.imports.retiring()), (PICTURES_BEHIND + 1, 20 - shown, PICTURES_BEHIND));
        assert_eq!(2 + waiting_textures(&mut cx), 2 + 2 * PICTURES_BEHIND);
        assert_eq!(world.surfaces.get(), PICTURES_BEHIND as u64 + 2, "refused pictures took surfaces of their own");
        // One frame completes: only the picture whose receipt it is leaves.
        complete(&mut cx, &world, 2);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (PICTURES_BEHIND - 1, 1));
        complete(&mut cx, &world, 20);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get(), world.premature.get()), (0, PICTURES_BEHIND, 0));
        assert_eq!(stream.imports.retiring(), 0);
        assert!(stream.present(&mut cx, &world), "the stream stayed held back after the GPU caught up");
    }

    #[test]
    fn concurrent_streams_retire_independently() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let world = Rc::new(World::default());
        let mut streams: [Stream; 3] = Default::default();
        let mut most = 0;
        let mut lag = VecDeque::from([0u64, 3, 1, 2, 2, 0, 1]);
        for beat in 0..1200u64 {
            for (index, stream) in streams.iter_mut().enumerate() {
                // The streams run at 60, 30 and 20 pictures a second.
                if beat % (index as u64 + 1) != 0 { continue; }
                assert!(stream.present(&mut cx, &world), "beat {beat}: stream {index} was held back");
                // The third stream's page is not painted for a while: its quad keeps one picture.
                if index != 2 || !(300..360).contains(&beat) { stream.draw(); }
            }
            let serial = submit(&mut cx, &[&streams[0], &streams[1], &streams[2]]);
            lag.rotate_left(1);
            complete(&mut cx, &world, serial.saturating_sub(lag[0]));
            cx.poll_picture_retirement();
            most = most.max(6 + waiting_textures(&mut cx));
            assert_eq!(world.premature.get(), 0, "beat {beat}");
            // The picture the unpainted quad names does not hold the other streams' back.
            if (310..360).contains(&beat) {
                assert_eq!(streams[2].imports.retiring(), 1);
                assert!(streams[0].imports.retiring() < PICTURES_BEHIND);
            }
        }
        assert!(most <= 3 * 10, "{most} textures alive at once");
        assert!(world.surfaces.get() <= 3 * 6, "the decoders needed {} surfaces", world.surfaces.get());
        assert!(streams.iter().all(|stream| stream.refused == 0));
    }

    #[test]
    fn a_closed_window_leaves_its_pictures_to_the_cx_until_their_frames_complete() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let world = Rc::new(World::default());
        let mut closing = Stream::default();
        let mut open = Stream::default();
        for stream in [&mut closing, &mut open] {
            stream.present(&mut cx, &world);
            stream.draw();
        }
        assert_eq!(submit(&mut cx, &[&closing, &open]), 1);
        // The window closes with its frame in flight: its store, stream and draw lists go.
        drop(closing);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (1, 0), "closing the window dropped a picture its frame reads");
        // The window left open keeps presenting; the closed one's picture still waits for serial 1.
        open.present(&mut cx, &world);
        open.draw();
        assert_eq!(submit(&mut cx, &[&open]), 2);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (2, 0));
        complete(&mut cx, &world, 1);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (1, 1));
        complete(&mut cx, &world, 2);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get(), world.premature.get()), (0, 2, 0));

        // A stream removed while its recording stays: the picture waits for the recording too.
        let mut removed = Stream::default();
        removed.present(&mut cx, &world);
        removed.draw();
        let recording = removed.recording.take();
        drop(removed);
        assert_eq!(submit(&mut cx, &[]), 3);
        complete(&mut cx, &world, 3);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (1, 2), "a picture a recording names left with its stream");
        drop(recording);
        assert_eq!((cx.poll_picture_retirement(), world.returned.get(), world.premature.get()), (0, 3, 0));
    }

    #[test]
    fn a_device_reset_retires_pictures_by_the_frames_it_completes() {
        let mut cx = Cx::new(Box::new(|_, _| {}));
        let world = Rc::new(World::default());
        let mut streams: [Stream; 2] = Default::default();
        for round in 0..3 {
            for (index, stream) in streams.iter_mut().enumerate() {
                stream.present(&mut cx, &world);
                // The second stream's quad keeps its first picture.
                if round == 0 || index == 0 { stream.draw(); }
            }
            submit(&mut cx, &[&streams[0], &streams[1]]);
        }
        // The device is lost with three frames in flight: no frame completes, nothing leaves.
        assert_eq!((cx.poll_picture_retirement(), world.returned.get()), (3, 1), "only the picture no recording sampled may leave");
        assert_eq!(world.premature.get(), 0);
        cx.hal_intake(0, HalEvent::DeviceReset { generation: 1 });
        world.completed.set(cx.frame_completed_serial());
        assert_eq!(world.completed.get(), 3, "the HAL completes the frames the lost device dropped");
        // The first stream's two pictures leave; the picture the second stream's quad names stays.
        assert_eq!((cx.poll_picture_retirement(), world.returned.get(), world.premature.get()), (1, 3, 0));
        streams[1].draw();
        assert_eq!((cx.poll_picture_retirement(), world.returned.get(), world.premature.get()), (0, 4, 0));
    }
}

/// The controllers the HAL told the session about, in the HAL's order (the order
/// `game_input_states` has), with their latest states.
#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
#[derive(Default)]
pub(crate) struct GameClient {
    infos: Vec<GameInputInfo>,
    /// What the app reads: `truth` with this frame's taps held (`latches`).
    states: Vec<GameInputState>,
    /// The latest states the HAL reported.
    truth: Vec<GameInputState>,
    latches: Vec<PressLatch>,
    /// Beside `states`, for the sticks among them.
    extras: Vec<JoystickExtras>,
    devices: Vec<game::GameDevice>,
}

#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
impl GameClient {
    // MakepadOS can have a local controller while running a hosted session.
    // Keep Studio's forwarded state as the fallback when the last one leaves.
    fn use_forwarded(&self, hosted: bool) -> bool {
        if cfg!(makepad_os) { self.devices.is_empty() } else { hosted && !cfg!(target_os = "linux") }
    }

    fn output(&self, id: LiveId, session: u32, submit: impl Fn(&makepad_hal::CmdWriter) + Send + Sync + 'static) -> Option<GameInputOutput> {
        let device = self.devices.iter().find(|d| d.id == id.0 && (d.vendor != 0 || d.output != game_output::NONE))?;
        let (vendor, product) = (device.vendor, device.product);
        Some(match device.output {
            // an output report goes to the HAL at once, from the thread of the app's force loop
            game_output::REPORTS => GameInputOutput::new(
                id,
                vendor,
                product,
                std::sync::Arc::new(move |report_id: u8, data: &[u8]| -> bool {
                    let mut w = makepad_hal::CmdWriter::new(session);
                    w.game_out(id.0, makepad_hal::media::game_op::REPORT, report_id as u32, 0, 0, 0, data);
                    submit(&w);
                    true
                }),
            ),
            // the platform's force effects: each target the app sets goes to the HAL at once
            game_output::FORCE => GameInputOutput::with_force(
                id,
                vendor,
                product,
                GameInputForce::forwarding(std::sync::Arc::new(move |t: ForceTarget| {
                    // The HAL takes no y force for a wheel, not even a negative zero.
                    let y = t.constant_y + 0.0;
                    let mut w = makepad_hal::CmdWriter::new(session);
                    w.game_out(id.0, makepad_hal::media::game_op::FORCE, t.constant.to_bits(), t.spring.to_bits(), t.damper.to_bits(), y.to_bits(), &[]);
                    submit(&w);
                })),
            ),
            // a device the app cannot drive: its identity only, writes fail
            _ => GameInputOutput::new(id, vendor, product, std::sync::Arc::new(|_, _| false)),
        })
    }

    /// A frame was delivered to the app: the taps it saw as held are released.
    pub(crate) fn frame_end(&mut self) {
        for ((latch, truth), state) in self.latches.iter_mut().zip(&self.truth).zip(&mut self.states) {
            latch.frame_end(truth);
            *state = latch.view(truth);
        }
    }
}

#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
fn joystick_extras(s: &game::GameState) -> JoystickExtras {
    match s {
        game::GameState::Joystick(j) => JoystickExtras { more_buttons: j.more_buttons, aux: j.aux, force_status: j.force_status },
        _ => JoystickExtras::default(),
    }
}

#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
fn cx_state(s: game::GameState) -> GameInputState {
    match s {
        game::GameState::Gamepad(p) => GameInputState::Gamepad(GamepadState {
            a: p.a,
            b: p.b,
            x: p.x,
            y: p.y,
            left_shoulder: p.left_shoulder,
            right_shoulder: p.right_shoulder,
            left_trigger: p.left_trigger,
            right_trigger: p.right_trigger,
            select: p.select,
            start: p.start,
            home: p.home,
            left_thumb: p.left_thumb,
            right_thumb: p.right_thumb,
            dpad_up: p.dpad_up,
            dpad_down: p.dpad_down,
            dpad_left: p.dpad_left,
            dpad_right: p.dpad_right,
            left_stick: Vec2 { x: p.left_stick[0], y: p.left_stick[1] },
            right_stick: Vec2 { x: p.right_stick[0], y: p.right_stick[1] },
            presses: p.presses,
        }),
        game::GameState::Wheel(w) => GameInputState::Wheel(WheelState { steering: w.steering, throttle: w.throttle, brake: w.brake, clutch: w.clutch, steer_force: w.steer_force, buttons: w.buttons }),
        game::GameState::Joystick(j) => GameInputState::Joystick(JoystickState { x: j.x, y: j.y, twist: j.twist, throttle: j.throttle, hat: j.hat, buttons: j.buttons }),
    }
}

/// The state of a registered realtime audio entry: the HAL calls `audio_output_entry` /
/// `audio_input_entry` with a pointer to it from the OS's audio thread. It stays alive until the
/// batch that replaced or cleared it has been submitted (then the HAL no longer calls it).
pub(crate) struct AudioCtx {
    _owner: Box<dyn std::any::Any>,
}

pub(crate) struct OutputCtx {
    f: AudioOutputFn,
    buffer: AudioBuffer,
}

pub(crate) struct InputCtx {
    f: AudioInputFn,
    buffer: AudioBuffer,
}

fn audio_entry_buffer() -> AudioBuffer {
    // Linux and Android transports split every negotiated period into this scratch quantum. Allocate
    // before registering the entry so resize in a realtime callback only changes the length.
    #[cfg(all(target_os = "linux", not(makepad_os)))]
    let (frames, channels) = (makepad_hal::linux::AUDIO_BLOCK_FRAMES, 2);
    #[cfg(target_os = "android")]
    let (frames, channels) = (makepad_hal::android::AUDIO_BLOCK_FRAMES, 2);
    // Elsewhere the device picks the period: room for 8192 frames of 8 channels up front, so
    // the callback's resize only changes the length (a larger period grows it once).
    #[cfg(not(any(all(target_os = "linux", not(makepad_os)), target_os = "android")))]
    let (frames, channels) = (8192, 8);
    let mut buffer = AudioBuffer::new_with_size(frames, channels);
    // New zeroed memory has no pages until it is written: write it here, not in the first callback.
    // `black_box` hides that the value is the zero already there, which keeps the write.
    buffer.data.fill(std::hint::black_box(0.0));
    buffer
}

/// When an audio entry's real-time code is compiled (Relax; nothing to wait for in a rustc build).
#[cfg(relax)]
type RealtimeReady = std::relax::Realtime;
#[cfg(not(relax))]
type RealtimeReady = ();

/// An audio entry whose real-time code Relax still compiles (`Cx::hal_audio_entry`).
#[cfg(relax)]
pub(crate) struct AudioWaiting {
    dir: u32,
    index: u32,
    entry: u64,
    ptr: u64,
    ready: std::relax::Realtime,
    /// the state of the entry the HAL calls for this slot until it has this one
    live: Option<AudioCtx>,
}

/// The entry the HAL calls on the device's real-time thread and the app's function it calls:
/// under Relax everything they reach is compiled before the entry goes to the HAL, in the
/// background (a first call there would stall the device: a glitch), within a bounded wait. The UI
/// thread is woken when it is ready.
#[cfg(relax)]
fn realtime_entry<F: ?Sized>(entry: &extern "C" fn(*mut c_void, *mut media::AudioBlock), f: &F) -> std::relax::Realtime {
    extern "C" fn wake() {
        crate::thread::SignalToUI::set_internal_signal();
    }
    let _ = std::relax::realtime(entry, None);
    std::relax::realtime(f, Some(wake))
}

fn block_info(b: &media::AudioBlock) -> AudioInfo {
    AudioInfo {
        device_id: AudioDeviceId(LiveId(b.device)),
        time: (b.has_time != 0).then_some(AudioTime { sample_time: b.sample_time, host_time: b.host_time, rate_scalar: b.rate_scalar }),
        sample_rate: b.sample_rate,
    }
}

/// The HAL's output entry: the app's render function fills a buffer, which goes into the block.
/// It catches its own panics (an `extern "C"` fn that unwinds aborts the process): a block whose
/// render panicked stays silent.
extern "C" fn audio_output_entry(ctx: *mut c_void, block: *mut media::AudioBlock) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `ctx` is the OutputCtx registered with this entry; the HAL calls the entry
        // serially per slot and does not call it after the command that replaced it returned
        let ctx = unsafe { &mut *(ctx as *mut OutputCtx) };
        let b = unsafe { &mut *block };
        let (frames, channels) = (b.frames as usize, b.channels as usize);
        ctx.buffer.resize(frames, channels);
        #[cfg(any(all(target_os = "linux", not(makepad_os)), target_os = "android"))]
        ctx.buffer.data.fill(0.0);
        (ctx.f)(block_info(b), &mut ctx.buffer);
        for c in 0..channels {
            // SAFETY: the block names `channels` planes of `frames` floats
            let plane = unsafe { std::slice::from_raw_parts_mut(*b.planes.add(c), frames) };
            plane.copy_from_slice(ctx.buffer.channel(c));
        }
    }));
}

/// The HAL's input entry: the block's samples go into a buffer the app's function reads.
extern "C" fn audio_input_entry(ctx: *mut c_void, block: *mut media::AudioBlock) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as in `audio_output_entry`
        let ctx = unsafe { &mut *(ctx as *mut InputCtx) };
        let b = unsafe { &*block };
        let (frames, channels) = (b.frames as usize, b.channels as usize);
        ctx.buffer.resize(frames, channels);
        for c in 0..channels {
            let plane = unsafe { std::slice::from_raw_parts(*b.planes.add(c), frames) };
            ctx.buffer.channel_mut(c).copy_from_slice(plane);
        }
        (ctx.f)(block_info(b), &ctx.buffer);
    }));
}

impl Permission {
    pub(crate) fn hal_code(self) -> u32 {
        match self {
            Permission::AudioInput => media::permission_kind::AUDIO_INPUT,
            Permission::Camera => media::permission_kind::CAMERA,
            Permission::HeadsetCamera => media::permission_kind::HEADSET_CAMERA,
            Permission::SceneAccess => media::permission_kind::SCENE_ACCESS,
            Permission::Location => media::permission_kind::LOCATION,
            Permission::ScreenCapture => media::permission_kind::SCREEN_CAPTURE,
        }
    }
}

fn permission_of(code: u32) -> Permission {
    match code {
        media::permission_kind::AUDIO_INPUT => Permission::AudioInput,
        media::permission_kind::CAMERA => Permission::Camera,
        media::permission_kind::HEADSET_CAMERA => Permission::HeadsetCamera,
        media::permission_kind::SCENE_ACCESS => Permission::SceneAccess,
        media::permission_kind::SCREEN_CAPTURE => Permission::ScreenCapture,
        _ => Permission::Location,
    }
}

#[cfg(test)]
#[test]
fn permission_screen_capture_wire_round_trip() {
    let code = Permission::ScreenCapture.hal_code();
    assert_eq!(code, 5);
    assert_eq!(permission_of(code), Permission::ScreenCapture);
    assert_eq!(crate::hosted_relay::permission_from_name("screen_capture"), Some(permission_of(code)));
}

#[cfg(all(test, any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux")))]
#[test]
fn a_flight_stick_brings_its_extras_and_keeps_them_while_it_stays() {
    use crate::event::game_input::force_status as status;
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let device = |id| game::GameDevice {
        id, name: "Stick".into(), announce: true, haptics: Default::default(),
        vendor: 1, product: 2, output: game_output::FORCE,
    };
    let stick = game::JoystickState {
        x: 0.5, buttons: 5, more_buttons: [1, 2, 1 << 31], aux: [0.1, -0.2, 0.3, -0.4, 1.0],
        force_status: game::force_status::SAFETY_SWITCH | game::force_status::EFFECT_PLAYING, ..Default::default()
    };
    cx.hal_media_event(HalEvent::GameDevices { devices: &game::pack_devices(&[device(7)]) });
    assert_eq!(cx.joystick_extras(0), JoystickExtras::default());
    cx.hal_media_event(HalEvent::GameInput { device: 7, state: &game::pack_state(&game::GameState::Joystick(stick)) });
    let extras = JoystickExtras { more_buttons: [1, 2, 1 << 31], aux: [0.1, -0.2, 0.3, -0.4, 1.0], force_status: status::SAFETY_SWITCH | status::EFFECT_PLAYING };
    assert_eq!(cx.joystick_extras(0), extras);
    assert_eq!(cx.game_input_state(0), Some(&GameInputState::Joystick(JoystickState { x: 0.5, buttons: 5, ..Default::default() })));
    // Another device moves it to index 1.
    cx.hal_media_event(HalEvent::GameDevices { devices: &game::pack_devices(&[device(8), device(7)]) });
    assert_eq!([0, 1, 2].map(|i| cx.joystick_extras(i)), [JoystickExtras::default(), extras, JoystickExtras::default()]);
    cx.hal_media_event(HalEvent::GameDevices { devices: &[] });
    assert_eq!(cx.joystick_extras(1), JoystickExtras::default());
    // One wire, two names for its bits.
    use game::force_status as hal;
    assert_eq!(
        [status::ACTUATORS_ENABLED, status::SAFETY_SWITCH, status::ACTUATOR_POWER, status::OVERRIDE_SWITCH, status::PAUSED, status::EFFECT_PLAYING],
        [hal::ACTUATORS_ENABLED, hal::SAFETY_SWITCH, hal::ACTUATOR_POWER, hal::OVERRIDE_SWITCH, hal::PAUSED, hal::EFFECT_PLAYING]
    );
}

#[cfg(all(test, any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux")))]
#[test]
fn game_input_device_state_and_force_round_trip() {
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let mut cx = Cx::new(Box::new(|_, _| {}));
    let id = LiveId(0x1_0000_0007);
    let device = game::GameDevice {
        id: id.0, name: "Controller".into(), announce: true, haptics: Default::default(),
        vendor: 1, product: 2, output: game_output::FORCE,
    };
    let state = game::pack_state(&game::GameState::Wheel(game::WheelState {
        steering: -0.5, throttle: 0.25, brake: 0.75, clutch: 1.0, buttons: 3, ..Default::default()
    }));
    cx.hal_media_event(HalEvent::GameDevices { devices: &game::pack_devices(&[device]) });
    cx.hal_media_event(HalEvent::GameInput { device: id.0, state: &state });
    assert_eq!(cx.game_input_infos(), vec![GameInputInfo { id, name: "Controller".into() }]);
    let wheel = GameInputState::Wheel(WheelState {
        steering: -0.5, throttle: 0.25, brake: 0.75, clutch: 1.0, buttons: 3, ..Default::default()
    });
    assert_eq!(cx.game_input_state(0), Some(&wheel));
    assert!(cx.game_input_output(id).unwrap().force().is_some());
    let count = Arc::new(AtomicUsize::new(0));
    let sent = count.clone();
    let output = cx.hal.game.output(id, 17, move |w| {
        assert_eq!(w.session(), 17);
        assert_eq!(w.len(), 1);
        let Some(makepad_hal::HalCmd::GameOut { id: dest, op, a, b, c, d, data }) = w.cmds()[0].decode(w.arena())
            else { panic!("expected GameOut") };
        assert_eq!((dest, op), (id.0, media::game_op::FORCE));
        let y = if sent.fetch_add(1, Ordering::Relaxed) == 0 { 0 } else { 0.75f32.to_bits() };
        assert_eq!((a, b, c, d), ((-0.5f32).to_bits(), 1.0f32.to_bits(), 0, y));
        assert!(data.is_empty());
    }).unwrap();
    assert!(!output.send_report(0, &[]));
    let target = ForceTarget { constant: -0.5, constant_y: -0.0, spring: 2.0, damper: f32::NAN };
    output.force().unwrap().set(target);
    output.force().unwrap().set(ForceTarget { constant_y: 0.75, ..target });
    assert_eq!(count.load(Ordering::Relaxed), 2);

    cx.in_makepad_studio = true;
    let remote = GameInputState::Gamepad(GamepadState::default());
    cx.game_input_remote.push(remote.clone());
    let local = cfg!(any(makepad_os, target_os = "linux"));
    assert_eq!(cx.game_input_state_mut(0).as_deref(), Some(if local { &wheel } else { &remote }));
    cx.hal_media_event(HalEvent::GameDevices { devices: &[] });
    cx.hal_media_event(HalEvent::GameInput { device: id.0, state: &state });
    assert!(cx.game_input_infos().is_empty());
    assert!(cx.game_input_output(id).is_none());
    assert_eq!(cx.game_input_state(0), if cfg!(all(target_os = "linux", not(makepad_os))) { None } else { Some(&remote) });
}

impl Cx {
    /// A permission check or request: the status arrives as `Event::PermissionResult`.
    pub(crate) fn hal_permission(&mut self, op: u32, permission: Permission, request_id: i32) {
        self.hal.frames.w.permission(op, permission.hal_code(), request_id as u32);
    }

    /// A system haptic (`media::haptic_kind::*`).
    #[cfg(target_os = "android")]
    pub(crate) fn hal_haptic(&mut self, kind: crate::cx_api::HapticFeedback) {
        use crate::cx_api::HapticFeedback;
        self.hal.frames.w.haptic(match kind {
            HapticFeedback::Click => makepad_hal::media::haptic_kind::CLICK,
            HapticFeedback::VirtualKey => makepad_hal::media::haptic_kind::VIRTUAL_KEY,
            HapticFeedback::Tick => makepad_hal::media::haptic_kind::TICK,
        });
    }

    pub(crate) fn hal_location(&mut self, op: u32) {
        self.hal.frames.w.location(op);
    }

    /// A MIDI client command (`midi_op::*`) with the port ids it lists.
    pub(crate) fn hal_midi_op(&mut self, op: u32, ports: &[u64]) {
        let ports = media::pack_u64s(ports);
        self.hal.frames.w.midi(op, 0, 0, &ports);
    }

    pub(crate) fn hal_use_audio(&mut self, dir: u32, options: u32, devices: &[AudioDeviceId]) {
        let ids: Vec<u64> = devices.iter().map(|d| d.0 .0).collect();
        self.hal.frames.w.audio_use(dir, options, &media::pack_u64s(&ids));
    }

    pub(crate) fn hal_audio_output(&mut self, index: usize, f: AudioOutputFn) {
        let mut ctx = Box::new(OutputCtx { f, buffer: audio_entry_buffer() });
        let ptr = &mut *ctx as *mut OutputCtx as u64;
        let entry: extern "C" fn(*mut c_void, *mut media::AudioBlock) = audio_output_entry;
        #[cfg(relax)]
        let ready = realtime_entry(&entry, &*ctx.f);
        #[cfg(not(relax))]
        let ready = ();
        self.hal_audio_entry(media::audio_dir::OUTPUT, index, entry as usize as u64, ptr, AudioCtx { _owner: ctx }, ready);
    }

    pub(crate) fn hal_audio_input(&mut self, index: usize, f: AudioInputFn) {
        let mut ctx = Box::new(InputCtx { f, buffer: audio_entry_buffer() });
        let ptr = &mut *ctx as *mut InputCtx as u64;
        let entry: extern "C" fn(*mut c_void, *mut media::AudioBlock) = audio_input_entry;
        #[cfg(relax)]
        let ready = realtime_entry(&entry, &*ctx.f);
        #[cfg(not(relax))]
        let ready = ();
        self.hal_audio_entry(media::audio_dir::INPUT, index, entry as usize as u64, ptr, AudioCtx { _owner: ctx }, ready);
    }

    /// Registers an audio entry with the HAL; under Relax once the code it runs on the device's
    /// thread is compiled, or after a bounded wait (a few hundred ms at most: audio starts
    /// promptly). The state of the entry the HAL calls now stays alive until the HAL has the new one.
    fn hal_audio_entry(&mut self, dir: u32, index: usize, entry: u64, ptr: u64, ctx: AudioCtx, ready: RealtimeReady) {
        let list = &mut self.hal.audio_ctx[dir as usize];
        if list.len() <= index {
            list.resize_with(index + 1, || None);
        }
        let old = std::mem::replace(&mut list[index], Some(ctx));
        #[cfg(relax)]
        {
            // a waiting entry of this slot never reached the HAL: its state goes, the state the
            // HAL calls stays with the new one
            let mut live = None;
            if let Some(i) = self.hal.audio_waiting.iter().position(|w| w.dir == dir && w.index == index as u32) {
                live = self.hal.audio_waiting.remove(i).live;
                self.hal.retired_ctx.extend(old);
            } else if ready.ready() {
                self.hal.retired_ctx.extend(old);
            } else {
                live = old;
            }
            if !ready.ready() {
                self.hal.audio_waiting.push(AudioWaiting { dir, index: index as u32, entry, ptr, ready, live });
                return;
            }
            self.hal.retired_ctx.extend(live);
        }
        #[cfg(not(relax))]
        {
            let () = ready;
            self.hal.retired_ctx.extend(old);
        }
        self.hal.frames.w.audio_entry(dir, index as u32, entry, ptr);
    }

    /// The waiting audio entries whose code is compiled go to the HAL (with the next batch).
    #[cfg(relax)]
    pub(crate) fn hal_audio_waiting_ready(&mut self) {
        if self.hal.audio_waiting.is_empty() {
            return;
        }
        let waiting = std::mem::take(&mut self.hal.audio_waiting);
        for w in waiting {
            if w.ready.ready() {
                self.hal.frames.w.audio_entry(w.dir, w.index, w.entry, w.ptr);
                self.hal.retired_ctx.extend(w.live);
            } else {
                self.hal.audio_waiting.push(w);
            }
        }
    }

    /// A texture whose storage the HAL makes: its HAL id.
    fn hal_external_texture(&mut self, id: TextureId) -> Id {
        self.hal.frames.external_texture(id.0, id.generation())
    }

    /// One plane of a native biplanar 4:2:0 picture the app holds, as a texture over the
    /// picture's own memory: nothing is copied (macOS: `handle` is the picture's global
    /// IOSurface id; luma samples as R8, chroma as RG8 at half size). The app keeps the picture
    /// alive while frames that draw the texture may still run on the GPU.
    pub fn import_picture_plane(&mut self, handle: u64, plane: PicturePlane) -> Texture {
        let kind = match plane {
            PicturePlane::Luma => makepad_hal::texture_handle::LUMA,
            PicturePlane::Chroma => makepad_hal::texture_handle::CHROMA,
        };
        self.import_image_handle(handle, kind)
    }

    /// Import a frame's scene depth as R32F. Sample .r for linear metres along the
    /// camera's -z axis. Keep the frame's sequence among the four newest pictures while
    /// a draw may still read the texture.
    pub fn import_depth_image(&mut self, handle: u64) -> Texture {
        self.import_image_handle(handle, makepad_hal::texture_handle::DEPTH_METRES)
    }

    /// Import a frame's confidence map as R8Unorm. Sampling .r gives the UInt8 code
    /// divided by 255. Keep the frame's sequence among the four newest pictures while
    /// a draw may still read the texture.
    pub fn import_confidence_image(&mut self, handle: u64) -> Texture {
        self.import_image_handle(handle, makepad_hal::texture_handle::CONFIDENCE)
    }

    /// A decoder's whole picture the app holds (`DecodedPicture::handle` of a GPU stream
    /// decoder whose pictures are not biplanar planes: Android's), as one texture over its
    /// memory for a `texture_video` slot: sampled there it gives the picture's raw Y'CbCr codes
    /// (.g = Y', .b = Cb, .r = Cr). Nothing is copied. The app keeps the picture alive while
    /// frames that draw the texture may still run on the GPU.
    pub fn import_picture(&mut self, handle: u64) -> Texture {
        self.import_image_handle(handle, makepad_hal::texture_handle::VIDEO)
    }

    /// A BGRA8 picture another GPU device shares (`handle`: its native export handle, on macOS an
    /// IOSurface id), as a texture over its memory: nothing is copied. The sharer keeps the
    /// picture alive while frames that draw the texture may still run on the GPU.
    pub fn import_shared_bgra(&mut self, handle: u64, width: u32, height: u32) -> Texture {
        let texture = Texture::new_with_format(self, TextureFormat::SharedBGRAu8 {
            id: crate::shared_framebuf::PresentableImageId::alloc(), width: width as usize, height: height as usize, initial: true,
        });
        let id = texture.texture_id();
        self.textures[id].alloc_shared();
        let hal = self.hal_external_texture(id);
        self.hal.frames.w.texture_import(hal, handle, makepad_hal::texture_handle::NATIVE);
        texture
    }

    fn import_image_handle(&mut self, handle: u64, kind: u32) -> Texture {
        let texture = Texture::new_with_format(self, TextureFormat::VideoYuvPlane);
        let id = self.hal_external_texture(texture.texture_id());
        self.hal.frames.w.texture_import(id, handle, kind);
        texture
    }

    /// Prepares video (or an audio file when `texture` is `None`) playback. The Y / U / V
    /// textures are made here and announced with `VideoYuvTexturesReady`, as every backend does.
    pub(crate) fn hal_prepare_video(&mut self, video_id: LiveId, source: VideoSource, texture: Option<TextureId>, autoplay: bool, looping: bool, camera_preview: CameraPreviewMode) {
        // Linux always delivers camera frames as textures: the preview mode is not consulted
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        let _ = camera_preview;
        #[cfg(all(target_os = "linux", not(makepad_os)))]
        if source.is_adaptive_manifest() && std::env::var_os("MAKEPAD_FORCE_SOFTWARE_VIDEO").is_some() {
            self.call_event_handler(&Event::VideoDecodingError(VideoDecodingErrorEvent {
                video_id, error: "MAKEPAD_FORCE_SOFTWARE_VIDEO cannot decode HLS/DASH manifests; unset it or use a progressive URL".into(),
            }));
            return;
        }
        let mut mode = 0u16;
        if autoplay {
            mode |= media::video_mode::AUTOPLAY;
        }
        if looping {
            mode |= media::video_mode::LOOP;
        }
        // the app's own decoder plays playback sessions, and everything when asked for
        if !matches!(source, VideoSource::Camera(..)) && (source.is_session() || std::env::var_os("MAKEPAD_FORCE_SOFTWARE_VIDEO").is_some()) {
            self.hal_start_software_video(video_id, texture, source, autoplay, looping);
            return;
        }
        let camera_source;
        let (kind, bytes): (u16, &[u8]) = match &source {
            VideoSource::Network(url) => (media::src_kind::NETWORK, url.as_bytes()),
            VideoSource::Filesystem(path) => (media::src_kind::FILE, path.as_bytes()),
            VideoSource::InMemory(data) => (media::src_kind::MEMORY, data.as_slice()),
            VideoSource::Camera(input, format) => {
                // a native preview: a native view shows the camera, no textures. Linux and Android
                // also deliver camera frames as textures; the other platforms only have the view.
                #[cfg(any(not(target_os = "linux"), makepad_os))]
                if camera_preview == CameraPreviewMode::Native || cfg!(not(target_os = "android")) {
                    self.hal_prepare_camera_preview(video_id, *input, *format);
                    return;
                }
                mode |= media::video_mode::CAMERA;
                camera_source = media::pack_u64s(&[input.0 .0, format.0 .0]);
                (media::src_kind::MEMORY, &camera_source)
            }
            // Unreachable: session sources returned through hal_start_software_video above.
            VideoSource::PlaybackSession(..) | VideoSource::Session(..) => return,
        };
        if let Some(mut old) = self.hal.software_videos.remove(&video_id) {
            old.cleanup();
        }
        self.hal.native_videos.insert(video_id, super::software_video::NativeVideo::new(texture, source.clone(), autoplay, looping));
        mode |= kind << media::video_mode::SRC_SHIFT;
        let Some(texture) = texture else {
            self.hal.frames.w.video_prepare(Id::NONE, mode | media::video_mode::AUDIO_ONLY, video_id.0, Id::NONE, Id::NONE, Id::NONE, bytes);
            return;
        };
        // YUV textures for the NV12 path; the widget binds them to its shader slots
        let tex_y = Texture::new_with_format(self, TextureFormat::VideoYuvPlane);
        let tex_u = Texture::new_with_format(self, TextureFormat::VideoYuvPlane);
        let tex_v = Texture::new_with_format(self, TextureFormat::VideoYuvPlane);
        let ids = [texture, tex_y.texture_id(), tex_u.texture_id(), tex_v.texture_id()].map(|t| self.hal_external_texture(t));
        self.hal.frames.w.video_prepare(ids[0], mode, video_id.0, ids[1], ids[2], ids[3], bytes);
        self.call_event_handler(&Event::VideoYuvTexturesReady(VideoYuvTexturesReady::planes(video_id, tex_y, tex_u, tex_v)));
    }

    pub(crate) fn hal_video_control(&mut self, video_id: LiveId, op: u32, arg: u64) {
        if self.hal_software_video_control(video_id, op, arg) {
            return;
        }
        match op {
            media::video_op::PLAY | media::video_op::RESUME | media::video_op::PAUSE => {
                if let Some(native) = self.hal.native_videos.get_mut(&video_id) {
                    native.playing = op != media::video_op::PAUSE;
                    native.settle(std::time::Instant::now());
                }
            }
            media::video_op::CLEANUP => self.hal_release_camera_preview(video_id),
            _ => {}
        }
        self.hal.frames.w.video_control(video_id.0, op, arg);
    }

    /// The media events of the HAL, as the events the widgets know.
    /// A message from a MIDI input, stamped by the HAL when it arrived: to every
    /// `MidiInput` (a player places it on its sample by the stamp).
    pub(crate) fn hal_midi_data(&mut self, port: u64, data: u32, time_ns: u64) {
        let message = (MidiPortId(LiveId(port)), MidiData::from(data), time_ns);
        self.hal.midi_senders.retain(|s| s.send(message).is_ok());
    }

    pub(crate) fn hal_media_event(&mut self, event: HalEvent<'_>) {
        match event {
            HalEvent::VideoPrepared { video, size, duration_ms, seekable, tracks } => {
                crate::trace!("media", "VideoPrepared video {video:x} {}x{} {duration_ms} ms seekable {seekable}", size[0], size[1]);
                if let Some(native) = self.hal.native_videos.get_mut(&LiveId(video)) {
                    // GStreamer owns its negotiation and fallback timing on Linux.
                    native.owes_picture = !cfg!(all(target_os = "linux", not(makepad_os))) && size[0] > 0 && size[1] > 0;
                    native.settle(std::time::Instant::now());
                }
                let (video_tracks, audio_tracks) = media::read_tracks(tracks);
                self.call_event_handler(&Event::VideoPlaybackPrepared(VideoPlaybackPreparedEvent {
                    video_id: LiveId(video),
                    video_width: size[0] as u32,
                    video_height: size[1] as u32,
                    duration: duration_ms as u128,
                    is_seekable: seekable,
                    video_tracks,
                    audio_tracks,
                }));
            }
            HalEvent::VideoFrame { video, pos_ms, yuv, matrix } => {
                if crate::trace_enabled("media") {
                    static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    let n = FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n == 1 || n % 30 == 0 {
                        crate::trace!("media", "VideoFrame #{n} video {video:x} pos {pos_ms} ms");
                    }
                }
                if let Some(native) = self.hal.native_videos.get_mut(&LiveId(video)) {
                    native.owes_picture = false;
                    native.settle(std::time::Instant::now());
                }
                self.call_event_handler(&Event::VideoTextureUpdated(VideoTextureUpdatedEvent {
                    video_id: LiveId(video),
                    current_position_ms: pos_ms as u128,
                    yuv: VideoYuvMetadata {
                        enabled: yuv & media::yuv::ENABLED != 0,
                        matrix,
                        biplanar: yuv & media::yuv::BIPLANAR != 0,
                        full_range: yuv & media::yuv::FULL_RANGE != 0,
                        rotation_steps: 0.0,
                        external: false,
                        array: false,
                    },
                    rgba_gl_2d: false,
                }));
            }
            HalEvent::VideoStatus { video, kind, text } => {
                let video_id = LiveId(video);
                match kind {
                    // the native player failed to prepare: the app's decoder tries
                    media::video_status::ERROR if self.hal.native_videos.get(&video_id).is_some_and(|n| !matches!(n.source, VideoSource::Camera(..)) && !(cfg!(all(target_os = "linux", not(makepad_os))) && n.source.is_adaptive_manifest())) => {
                        let reason = String::from_utf8_lossy(text).into_owned();
                        self.hal_switch_to_software(video_id, &reason);
                    }
                    media::video_status::RELEASED if self.hal.native_videos.get(&video_id).is_some_and(|n| n.swallow_release) => {
                        // the release the switch to software asked for
                        self.hal.native_videos.remove(&video_id);
                    }
                    media::video_status::RELEASED => {
                        self.hal.native_videos.remove(&video_id);
                        self.call_event_handler(&Event::VideoPlaybackResourcesReleased(VideoPlaybackResourcesReleasedEvent { video_id }))
                    }
                    media::video_status::COMPLETED => self.call_event_handler(&Event::VideoPlaybackCompleted(VideoPlaybackCompletedEvent { video_id })),
                    _ => self.call_event_handler(&Event::VideoDecodingError(VideoDecodingErrorEvent { video_id, error: String::from_utf8_lossy(text).into_owned() })),
                }
            }
            HalEvent::VideoRanges { video, kind, ranges } => {
                let video_id = LiveId(video);
                let ranges = media::read_ranges(ranges);
                match kind {
                    media::ranges::SEEKABLE => self.call_event_handler(&Event::VideoSeekableRanges(VideoSeekableRangesEvent { video_id, ranges })),
                    _ => self.call_event_handler(&Event::VideoBufferedRanges(VideoBufferedRangesEvent { video_id, ranges })),
                }
            }
            HalEvent::AudioDevices { devices } => {
                let descs = media::read_audio_devices(devices)
                    .into_iter()
                    .map(|d| AudioDeviceDesc {
                        device_id: AudioDeviceId(LiveId(d.id)),
                        device_type: match d.kind {
                            media::device_kind::INPUT => AudioDeviceType::Input,
                            media::device_kind::LOOPBACK => AudioDeviceType::Loopback,
                            _ => AudioDeviceType::Output,
                        },
                        is_default: d.is_default,
                        has_failed: d.has_failed,
                        channel_count: d.channels as usize,
                        name: d.name,
                    })
                    .collect();
                self.call_event_handler(&Event::AudioDevices(AudioDevicesEvent { descs }));
            }
            HalEvent::MidiPorts { ports } => {
                crate::trace!("media", "MidiPorts {} ports", media::read_midi_ports(ports).len());
                let descs = media::read_midi_ports(ports)
                    .into_iter()
                    .map(|p| MidiPortDesc { name: p.name, port_id: MidiPortId(LiveId(p.id)), port_type: if p.output { MidiPortType::Output } else { MidiPortType::Input } })
                    .collect();
                self.call_event_handler(&Event::MidiPorts(MidiPortsEvent { descs }));
            }
            HalEvent::Location { kind, lon, lat, accuracy, time, alt, speed, heading, text } => {
                let opt = |v: f32| (!v.is_nan()).then_some(v as f64);
                match kind {
                    media::location_kind::FIX => self.call_event_handler(&Event::LocationUpdate(LocationUpdateEvent {
                        lon,
                        lat,
                        accuracy_m: accuracy,
                        altitude_m: opt(alt),
                        speed_mps: opt(speed),
                        heading_deg: opt(heading),
                        time,
                    })),
                    media::location_kind::DENIED => self.call_event_handler(&Event::LocationError(LocationErrorEvent::PermissionDenied)),
                    _ => self.call_event_handler(&Event::LocationError(LocationErrorEvent::Unavailable(String::from_utf8_lossy(text).into_owned()))),
                }
            }
            HalEvent::Permission { req, kind, status } => {
                crate::trace!("media", "Permission req {req} kind {kind} status {status}");
                let status = match status {
                    media::permission_status::GRANTED => PermissionStatus::Granted,
                    media::permission_status::DENIED_CAN_RETRY => PermissionStatus::DeniedCanRetry,
                    media::permission_status::DENIED_PERMANENT => PermissionStatus::DeniedPermanent,
                    _ => PermissionStatus::NotDetermined,
                };
                self.call_event_handler(&Event::PermissionResult(PermissionResult { permission: permission_of(kind), request_id: req as i32, status }));
            }
            #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
            HalEvent::GameDevices { devices } => {
                let list = game::read_devices(devices);
                let old: Vec<GameInputInfo> = std::mem::take(&mut self.hal.game.infos);
                let old_states = std::mem::take(&mut self.hal.game.states);
                let old_truth = std::mem::take(&mut self.hal.game.truth);
                let old_latches = std::mem::take(&mut self.hal.game.latches);
                let old_extras = std::mem::take(&mut self.hal.game.extras);
                let mut infos = Vec::new();
                let mut states = Vec::new();
                let (mut truth, mut latches, mut extras) = (Vec::new(), Vec::new(), Vec::new());
                for d in &list {
                    let info = GameInputInfo { id: LiveId(d.id), name: d.name.clone() };
                    // a device that stays keeps its state (and its latch) until the HAL reports a new one
                    match old.iter().position(|o| o.id == info.id) {
                        Some(i) => {
                            states.push(old_states[i].clone());
                            truth.push(old_truth[i].clone());
                            latches.push(old_latches[i].clone());
                            extras.push(old_extras[i]);
                        }
                        None => {
                            let idle = GameInputState::Gamepad(GamepadState::default());
                            states.push(idle.clone());
                            truth.push(idle);
                            // its first report sets the latch's base: counts before it are no taps
                            latches.push(PressLatch::default());
                            extras.push(JoystickExtras::default());
                        }
                    }
                    infos.push(info);
                }
                let announced = |l: &[game::GameDevice], id: u64| l.iter().any(|d| d.id == id && d.announce);
                let was: Vec<game::GameDevice> = std::mem::take(&mut self.hal.game.devices);
                let gone: Vec<GameInputInfo> = old.into_iter().filter(|o| announced(&was, o.id.0) && !announced(&list, o.id.0)).collect();
                let new: Vec<GameInputInfo> = infos.iter().filter(|i| announced(&list, i.id.0) && !announced(&was, i.id.0)).cloned().collect();
                self.hal.game.infos = infos;
                self.hal.game.states = states;
                self.hal.game.truth = truth;
                self.hal.game.latches = latches;
                self.hal.game.extras = extras;
                self.hal.game.devices = list;
                for info in gone {
                    self.call_event_handler(&Event::GameInputConnected(GameInputConnectedEvent::Disconnected(info)));
                }
                for info in new {
                    self.call_event_handler(&Event::GameInputConnected(GameInputConnectedEvent::Connected(info)));
                }
            }
            #[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
            HalEvent::GameInput { device, state } => {
                if let (Some(index), Some(state)) = (self.hal.game.infos.iter().position(|i| i.id.0 == device), game::read_state(state)) {
                    self.hal.game.extras[index] = joystick_extras(&state);
                    let truth = cx_state(state);
                    self.hal.game.states[index] = self.hal.game.latches[index].view(&truth);
                    self.hal.game.truth[index] = truth;
                }
            }
            #[cfg(target_vendor = "apple")]
            HalEvent::ScreenSurface { window, size, handle } => {
                // the HAL passes one reference of the capture buffer to the recorders' sinks
                let surface = crate::screen_capture::ScreenCaptureSurface {
                    inner: crate::screen_capture::SurfaceInner(handle as makepad_apple_sys::CVPixelBufferRef),
                    width: size[0] as u32,
                    height: size[1] as u32,
                    time_ns: 0,
                };
                crate::screen_capture::deliver_capture_surface(Some(window.index as usize), surface);
            }
            #[cfg(target_os = "windows")]
            HalEvent::ScreenSurface { window, size, handle } => {
                // the HAL passes one reference of its capture texture (on its device) to the sinks
                use crate::windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
                let Ok(texture) = (unsafe { ID3D11Texture2D::from_raw(handle as *mut std::ffi::c_void) }) else { return };
                let Ok(device) = (unsafe { texture.as_ID3D11DeviceChild().GetDevice() }) else { return };
                let surface = crate::screen_capture::ScreenCaptureSurface {
                    inner: crate::screen_capture::SurfaceInner { texture, device },
                    width: size[0] as u32,
                    height: size[1] as u32,
                    time_ns: 0,
                };
                crate::screen_capture::deliver_capture_surface(Some(window.index as usize), surface);
            }
            HalEvent::MidiData { .. } => {}
            #[cfg(all(target_os = "linux", not(makepad_os)))]
            HalEvent::ScreenSurface { window, size: _, handle } => {
                let lease = makepad_hal::linux::capture_surface::take_lease(self.hal.frames.w.session(), handle);
                if lease.found() {
                    let (width, height) = (lease.width(), lease.height());
                    crate::screen_capture::deliver_capture_surface(Some(window.index as usize), crate::screen_capture::ScreenCaptureSurface {
                        inner: crate::screen_capture::SurfaceInner(std::sync::Arc::new(lease)), width, height, time_ns: 0,
                    });
                }
            }
            _ => {}
        }
    }
}

#[cfg(all(target_os = "linux", not(makepad_os)))]
impl crate::screen_capture::MappedCapture for makepad_hal::linux::capture_surface::CaptureLease {
    fn bytes(&self) -> &[u8] { self.bytes() }
    fn stride(&self) -> usize { self.width() as usize * 4 }
    fn bgra(&self) -> bool { self.bgra() }
}

#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
impl Cx {
    /// The buttons, axes and motor status of the stick at `index` of `game_input_states` that its
    /// [`JoystickState`] has no room for. Zero for other devices and for states from Studio.
    pub fn joystick_extras(&self, index: usize) -> JoystickExtras {
        if self.hal.game.use_forwarded(self.in_makepad_studio) {
            return JoystickExtras::default();
        }
        self.hal.game.extras.get(index).copied().unwrap_or_default()
    }
}

#[cfg(any(makepad_os, target_vendor = "apple", target_os = "windows", target_os = "linux"))]
impl CxGameInputApi for Cx {
    fn game_input_state(&mut self, index: usize) -> Option<&GameInputState> {
        self.game_input_states().get(index)
    }

    fn game_input_state_mut(&mut self, index: usize) -> Option<&mut GameInputState> {
        self.game_input_states_mut().get_mut(index)
    }

    fn game_input_states(&mut self) -> &[GameInputState] {
        if self.hal.game.use_forwarded(self.in_makepad_studio) {
            return &self.game_input_remote;
        }
        &self.hal.game.states
    }

    fn game_input_states_mut(&mut self) -> &mut [GameInputState] {
        if self.hal.game.use_forwarded(self.in_makepad_studio) {
            return &mut self.game_input_remote;
        }
        &mut self.hal.game.states
    }

    fn game_input_infos(&mut self) -> Vec<GameInputInfo> {
        self.hal.game.infos.clone()
    }

    fn game_input_output(&mut self, id: LiveId) -> Option<GameInputOutput> {
        self.hal.game.output(id, self.hal.frames.w.session(), |w| makepad_hal::hal_submit(&w.buf()))
    }

    fn gamepad_haptic_capabilities(&mut self, id: LiveId) -> GamepadHapticCapabilities {
        self.hal
            .game
            .devices
            .iter()
            .find(|d| d.id == id.0)
            .map(|d| GamepadHapticCapabilities { handles: d.haptics.handles, separate_handles: d.haptics.separate_handles })
            .unwrap_or_default()
    }

    fn gamepad_haptic_pulse(&mut self, id: LiveId, pulse: GamepadHapticPulse) -> bool {
        let handles = self.hal.game.devices.iter().any(|d| d.id == id.0 && d.haptics.handles);
        if handles {
            let f = f32::to_bits;
            self.hal.frames.w.game_out(id.0, makepad_hal::media::game_op::PULSE, f(pulse.left), f(pulse.right), f(pulse.sharpness), f(pulse.duration_s), &[]);
        }
        handles
    }
}
