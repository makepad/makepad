//! The duck's own eyes: from a camera's pictures and the microphones to where the head turns.
//!
//! Three parts that never wait for each other:
//!
//! - [`FrameTap`] takes a copy of a picture from whoever has the camera, and [`MicTap`] adds up how loud it is. Both
//!   cost next to nothing while nobody looks.
//! - [`Watcher`], a thread that may be slow, finds the faces, compares their lips with the sound and hands on an
//!   [`Observation`].
//! - [`MotionCore`](crate::MotionCore) turns the head in its own steps, see `face_reflex::ActiveSpeakerReflex`.
//!
//! All times are in ms, wrap, and are of the clock that the motion core goes by.

use crate::bridge::Eyes;
use alloc::{string::String, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use duck_ctl::wire::{self, FaceReflexState, Message, ReflexPhase, WireFace};
use face_reflex::{sqrt_f32, FaceBox, Faces, LipSyncTracker, LipVerdict, Observation, Phase, ReflexStatus, Seen, UltraFace, UltraFaceScratch, MAX_TRACKS};

// ---- Pictures ----

/// The largest picture that is kept. A larger one is kept without some of its pixels.
pub const MOST_WIDTH: usize = 640;
pub const MOST_HEIGHT: usize = 480;
const PICTURE_BYTES: usize = MOST_WIDTH * MOST_HEIGHT * 3 / 2;

/// A picture in NV12, where its rows may be further apart than they are long.
#[derive(Clone, Copy)]
pub struct Nv12<'a> {
    pub y: &'a [u8],
    pub uv: &'a [u8],
    pub width: usize,
    pub height: usize,
    pub y_stride: usize,
    pub uv_stride: usize,
}

impl Nv12<'_> {
    /// Each row is there, and there are some.
    fn is_whole(&self) -> bool {
        let holds = |bytes: &[u8], stride: usize, rows: usize| {
            stride >= self.width && (rows - 1).checked_mul(stride).and_then(|last| last.checked_add(self.width)).is_some_and(|end| end <= bytes.len())
        };
        self.width >= 4 && self.height >= 2 && self.width % 2 == 0 && self.height % 2 == 0
            && holds(self.y, self.y_stride, self.height) && holds(self.uv, self.uv_stride, self.height / 2)
    }
}

/// Nobody wants a picture.
const IDLE: u32 = 0;
const WANTED: u32 = 1;
/// The camera's side writes.
const WRITING: u32 = 2;
const FULL: u32 = 3;

/// Room for one picture, between one who has the camera and one who looks. All zeros at first, so that a static one
/// takes no room in an image. Only whoever `state` names touches the rest.
pub struct FrameTap {
    state: AtomicU32,
    at_ms: AtomicU32,
    /// The width, and the height in the upper half.
    size: AtomicU32,
    bytes: [AtomicU32; PICTURE_BYTES / 4],
}

/// How large a picture in a [`FrameTap`] is, and when it was taken. Its rows are packed, and the colours follow the light.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Picture {
    pub at_ms: u32,
    pub width: usize,
    pub height: usize,
}

impl Picture {
    /// Its light and its colours at the front of `bytes`.
    fn planes<'a>(&self, bytes: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
        let light = self.width * self.height;
        bytes.get(..light + light / 2)?.split_at_checked(light)
    }
}

impl FrameTap {
    pub const fn new() -> Self {
        Self { state: AtomicU32::new(IDLE), at_ms: AtomicU32::new(0), size: AtomicU32::new(0), bytes: [const { AtomicU32::new(0) }; PICTURE_BYTES / 4] }
    }

    /// For the camera's side: whether the next picture would be taken. One look at an atomic.
    pub fn is_wanted(&self) -> bool {
        self.state.load(Ordering::Relaxed) == WANTED
    }

    /// Copies a picture that was taken at `at_ms`, if one is wanted. True if it did: the other side has something to do.
    /// `picture` should lie in cached memory, as it is read byte by byte.
    pub fn offer(&self, at_ms: u32, picture: &Nv12) -> bool {
        if !self.is_wanted() || !picture.is_whole() {
            return false;
        }
        // Every how manieth pixel stays, either way.
        let step = picture.width.div_ceil(MOST_WIDTH).max(picture.height.div_ceil(MOST_HEIGHT));
        let (width, height) = (picture.width / step & !3, picture.height / step & !1);
        if width == 0 || height == 0 || self.state.compare_exchange(WANTED, WRITING, Ordering::Acquire, Ordering::Relaxed).is_err() {
            return false;
        }
        let (light, colours) = self.bytes.split_at(width * height / 4);
        let mut row = [0; MOST_WIDTH];
        let row = &mut row[..width];
        for (to, from) in light.chunks_exact(width / 4).zip(picture.y.chunks(picture.y_stride).step_by(step)) {
            row.iter_mut().zip(from.iter().step_by(step)).for_each(|(to, from)| *to = *from);
            store(to, row);
        }
        for (to, from) in colours.chunks_exact(width / 4).take(height / 2).zip(picture.uv.chunks(picture.uv_stride).step_by(step)) {
            let pairs = from.as_chunks::<2>().0.iter().step_by(step);
            row.as_chunks_mut::<2>().0.iter_mut().zip(pairs).for_each(|(to, from)| *to = *from);
            store(to, row);
        }
        self.at_ms.store(at_ms, Ordering::Relaxed);
        self.size.store((width | height << 16) as u32, Ordering::Relaxed);
        self.state.store(FULL, Ordering::Release);
        true
    }

    /// For the one who looks: wants the next picture from now on.
    pub fn ask(&self) {
        // One that is there already, or on its way, is as good.
        let _ = self.state.compare_exchange(IDLE, WANTED, Ordering::Release, Ordering::Relaxed);
    }

    /// The picture that was asked for, once it is there. `to` is as long as [`Watcher`] makes it.
    fn take(&self, to: &mut [u8]) -> Option<Picture> {
        if self.state.load(Ordering::Acquire) != FULL {
            return None;
        }
        let size = self.size.load(Ordering::Relaxed) as usize;
        let picture = Picture { at_ms: self.at_ms.load(Ordering::Relaxed), width: size & 0xffff, height: size >> 16 };
        let words = self.bytes[..picture.width * picture.height * 3 / 8].iter();
        to.as_chunks_mut::<4>().0.iter_mut().zip(words).for_each(|(to, word)| *to = word.load(Ordering::Relaxed).to_ne_bytes());
        self.state.store(IDLE, Ordering::Release);
        Some(picture)
    }
}

impl Default for FrameTap {
    fn default() -> Self {
        Self::new()
    }
}

fn store(to: &[AtomicU32], row: &[u8]) {
    to.iter().zip(row.as_chunks::<4>().0).for_each(|(to, bytes)| to.store(u32::from_ne_bytes(*bytes), Ordering::Relaxed));
}

// ---- Sound ----

/// How loud it was since somebody last asked, between one who has the microphones and one who wants to know.
#[derive(Default)]
pub struct MicTap {
    /// The number of samples in the upper bits, and a 64th of the sum of their squares in the lower [`POWER_BITS`]: one
    /// word, so that the two always belong together.
    heard: AtomicU64,
}

const POWER_BITS: u32 = 44;
/// A second. What nobody asked for by then is forgotten, and both numbers keep within their bits.
const MOST_SAMPLES: u64 = 16_000;

impl MicTap {
    pub const fn new() -> Self {
        Self { heard: AtomicU64::new(0) }
    }

    /// For the microphones' side: the next samples, 16,000 a second and about 20 ms at once.
    pub fn hear(&self, samples: &[i16]) {
        // More at once than a second's worth never comes.
        let samples = &samples[..samples.len().min(MOST_SAMPLES as usize)];
        if samples.is_empty() {
            return;
        }
        let (sum, squares) = samples.iter().fold((0i64, 0u64), |(sum, squares), s| (sum + i64::from(*s), squares + u64::from(s.unsigned_abs()).pow(2)));
        // Without the microphone's constant share, which is no sound.
        let constant = (sum * sum) as u64 / samples.len() as u64;
        let power = squares.saturating_sub(constant) >> 6;
        let add = |heard: u64| {
            let before = if heard >> POWER_BITS >= MOST_SAMPLES { 0 } else { heard };
            Some(before + ((samples.len() as u64) << POWER_BITS | power))
        };
        let _ = self.heard.try_update(Ordering::Relaxed, Ordering::Relaxed, add);
    }

    /// The sound since the last call, 1 for full scale. `None` if there was none to hear: the microphones are closed.
    pub fn take_rms(&self) -> Option<f32> {
        let heard = self.heard.swap(0, Ordering::Relaxed);
        let (samples, power) = (heard >> POWER_BITS, heard & ((1 << POWER_BITS) - 1));
        (samples != 0).then(|| sqrt_f32(power as f32 * 64. / samples as f32) / 32768.)
    }
}

// ---- Looking ----

/// Finds the faces in a picture with packed rows.
pub trait FaceFinder {
    fn find(&mut self, y: &[u8], uv: &[u8], width: usize, height: usize) -> Faces;
}

/// The network with the memory that it works in.
pub struct Network {
    net: UltraFace,
    scratch: UltraFaceScratch,
}

impl Network {
    /// Reads a model's file, which is not needed afterwards. The only thing here that allocates, with [`Watcher::new`].
    pub fn read(onnx: &[u8]) -> Result<Self, String> {
        let net = UltraFace::from_onnx(onnx)?;
        let scratch = net.scratch()?;
        Ok(Self { net, scratch })
    }
}

impl FaceFinder for Network {
    fn find(&mut self, y: &[u8], uv: &[u8], width: usize, height: usize) -> Faces {
        self.net.detect_nv12(y, uv, width, height, &mut self.scratch)
    }
}

/// Looks at one picture after another.
pub struct Watcher<'a, F> {
    finder: F,
    lips: LipSyncTracker,
    bytes: Vec<u8>,
    eyes: Eyes<'a>,
    frames: &'a FrameTap,
    mic: &'a MicTap,
}

impl<'a, F: FaceFinder> Watcher<'a, F> {
    /// Without memory the eyes come back, for another try. Wants the first picture at once.
    pub fn new(finder: F, eyes: Eyes<'a>, frames: &'a FrameTap, mic: &'a MicTap) -> Result<Self, Eyes<'a>> {
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(PICTURE_BYTES).is_err() {
            return Err(eyes);
        }
        bytes.resize(PICTURE_BYTES, 0);
        frames.ask();
        Ok(Self { finder, lips: LipSyncTracker::default(), bytes, eyes, frames, mic })
    }

    /// Finds the faces with another finder from now on.
    pub fn look_with(&mut self, finder: F) {
        self.finder = finder;
    }

    /// Looks at the picture that waits, tells the motion core what it shows and wants the next. `None` if none waits:
    /// call it again once [`FrameTap::offer`] took one.
    pub fn look(&mut self) -> Option<Observation> {
        let picture = self.frames.take(&mut self.bytes)?;
        // Both as they were when the picture came, which is before the network takes its time.
        let (sound, head_rad_s) = (self.mic.take_rms(), self.eyes.head_rad_s());
        let Picture { at_ms, width, height } = picture;
        let seen = picture.planes(&self.bytes).map(|(y, uv)| {
            let faces = self.finder.find(y, uv, width, height);
            self.lips.update(at_ms, (y, width, height), &faces, sound, head_rad_s)
        });
        // Only now: a picture from before would be old by the time it is looked at.
        self.frames.ask();
        let seen = seen?;
        self.eyes.show(&seen);
        Some(seen)
    }
}

// ---- Between the cores ----

const FACE_WORDS: usize = 7;
pub(crate) const SIGHT_WORDS: usize = 3 + MAX_TRACKS * FACE_WORDS;

pub(crate) fn to_words(seen: &Observation) -> [u32; SIGHT_WORDS] {
    let mut words = [0; SIGHT_WORDS];
    let (head, faces) = words.split_at_mut(3);
    head.copy_from_slice(&[seen.at_ms, seen.aspect.to_bits(), u32::from(seen.hears_speech) | (seen.faces().len() as u32) << 1]);
    for (to, Seen { id, face, verdict }) in faces.as_chunks_mut::<FACE_WORDS>().0.iter_mut().zip(seen.faces()) {
        let flags = u32::from(verdict.is_talking) << 16 | u32::from(verdict.had_speech) << 17;
        let [a, b, c, d, e, f] = [face.x1, face.y1, face.x2, face.y2, face.score, verdict.score].map(f32::to_bits);
        *to = [u32::from(*id) | flags, a, b, c, d, e, f];
    }
    words
}

pub(crate) fn from_words(words: &[u32; SIGHT_WORDS]) -> Observation {
    let ([at_ms, aspect, flags], faces) = words.split_first_chunk().unwrap_or((&[0; 3], &[]));
    let seen = faces.as_chunks::<FACE_WORDS>().0.iter().take((flags >> 1) as usize).map(|[id, floats @ ..]| {
        let [x1, y1, x2, y2, score, lips] = floats.map(f32::from_bits);
        Seen { id: *id as u16, face: FaceBox { x1, y1, x2, y2, score }, verdict: LipVerdict { score: lips, is_talking: id >> 16 & 1 != 0, had_speech: id >> 17 & 1 != 0 } }
    });
    Observation::new(*at_ms, f32::from_bits(*aspect), flags & 1 != 0, seen)
}

// ---- To the driver ----

/// A [`Message::FaceReflex`] as it goes on the wire.
pub(crate) const REFLEX_FRAME: usize = wire::HEADER + wire::FACE_REFLEX;

/// Empty if it cannot be told, which the size rules out.
pub(crate) fn to_frame(status: &ReflexStatus) -> [u8; REFLEX_FRAME] {
    let mut frame = [0; REFLEX_FRAME];
    if Message::FaceReflex(to_wire(status)).encode_into(&mut frame).is_err() {
        frame = [0; REFLEX_FRAME];
    }
    frame
}

/// Numbers out of range end at the range's end, and what is no number becomes 0, as a cast has it.
fn to_wire(status: &ReflexStatus) -> FaceReflexState {
    let share = |v: f32| (v * 65535. + 0.5) as u16;
    let face = status.face.map(|seen| {
        let [x, y] = seen.face.middle();
        WireFace { x: share(x), y: share(y), width: share(seen.face.width()), height: share(seen.face.height()) }
    });
    let [yaw_mrad, pitch_mrad] = status.head_rad.map(|rad| (rad * 1000.) as i16);
    FaceReflexState {
        phase: match status.phase {
            Phase::Idle => ReflexPhase::Idle,
            Phase::Tracking => ReflexPhase::Tracking,
            Phase::WakeVerify => ReflexPhase::WakeVerify,
            Phase::Scanning => ReflexPhase::Scanning,
        },
        lip_talking: status.lip_talking,
        hears_speech: status.hears_speech,
        faces: status.faces,
        lip_score: status.face.map_or(0, |seen| (seen.verdict.score * 255. + 0.5) as u8),
        face,
        yaw_mrad,
        pitch_mrad,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bridge, DuckTransport, IoCore, MotionBoard, MotionCore, MotionEnd, NoAudio, NoBodyImu, NoCamera, Senses};
    use core::cell::RefCell;
    use duck_ctl::config::STANDING;
    use duck_ctl::wire::{kind, RobotState, WireMode};
    use duck_ctl::{Config, Servo, ServoConfig, ServoMap, SERVOS};
    use dxl2::{crc::crc16, packet, xl330, BusConfig, DxlBus, HalfDuplexSerial};
    use makepad_os_core::net_proto::Endpoint;
    use std::{boxed::Box, collections::VecDeque, vec};

    /// Light that counts up, and colours that tell their place.
    fn picture(width: usize, height: usize, stride: usize) -> (Vec<u8>, Vec<u8>) {
        let y = (0..stride * height).map(|i| if i % stride < width { (i % stride + i / stride * 3) as u8 } else { 0xee }).collect();
        let uv = (0..stride * height / 2).map(|i| if i % stride < width { (i % stride / 2 * 2 + i % 2 * 101 + i / stride * 5) as u8 } else { 0xee }).collect();
        (y, uv)
    }

    fn nv12<'a>((y, uv): &'a (Vec<u8>, Vec<u8>), width: usize, height: usize, stride: usize) -> Nv12<'a> {
        Nv12 { y, uv, width, height, y_stride: stride, uv_stride: stride }
    }

    #[test]
    fn a_picture_is_taken_only_when_one_is_wanted() {
        let (tap, mut out) = (Box::new(FrameTap::new()), vec![0; PICTURE_BYTES]);
        let small = picture(320, 240, 384);
        let view = nv12(&small, 320, 240, 384);
        assert!(!tap.offer(1, &view) && tap.take(&mut out).is_none(), "nobody looks");
        tap.ask();
        assert!(tap.offer(2, &view) && !tap.offer(3, &view), "one, until it is asked for again");
        tap.ask();
        let taken = tap.take(&mut out).unwrap();
        assert_eq!(taken, Picture { at_ms: 2, width: 320, height: 240 });
        let (y, uv) = taken.planes(&out).unwrap();
        for (i, light) in y.iter().enumerate() { assert_eq!(*light, small.0[i / 320 * 384 + i % 320]) }
        for (i, colour) in uv.iter().enumerate() { assert_eq!(*colour, small.1[i / 320 * 384 + i % 320]) }
        assert!(tap.take(&mut out).is_none(), "once");

        // Every second pixel of a large one, and both colours of each pair.
        tap.ask();
        let large = picture(1280, 720, 1280);
        assert!(tap.offer(4, &nv12(&large, 1280, 720, 1280)));
        let taken = tap.take(&mut out).unwrap();
        assert_eq!(taken, Picture { at_ms: 4, width: 640, height: 360 });
        let (y, uv) = taken.planes(&out).unwrap();
        for (i, light) in y.iter().enumerate() { assert_eq!(*light, large.0[i / 640 * 2 * 1280 + i % 640 * 2]) }
        for (i, colour) in uv.iter().enumerate() { assert_eq!(*colour, large.1[i / 640 * 2 * 1280 + i % 640 / 2 * 4 + i % 2]) }

        // What is not as long as it says, or has no sensible shape, leaves the wish open.
        tap.ask();
        for (width, height, stride) in [(320, 242, 384), (386, 240, 384), (0, 0, 0), (320, 0, 384), (321, 240, 384), (320, 240, usize::MAX), (4, 1 << 40, 4)] {
            assert!(!tap.offer(5, &nv12(&small, width, height, stride)), "{width}x{height}");
        }
        let thin = (vec![0; 4 * 4000], vec![0; 4 * 2000]);
        assert!(!tap.offer(5, &nv12(&thin, 4, 4000, 4)), "nothing would be left of its width");
        assert!(tap.is_wanted());
    }

    #[test]
    fn loudness_is_counted_without_the_constant_share() {
        let tap = MicTap::new();
        assert_eq!(tap.take_rms(), None, "closed");
        tap.hear(&[]);
        assert_eq!(tap.take_rms(), None);
        let wave = |high: i16, low: i16| -> [i16; 320] { core::array::from_fn(|i| if i % 2 == 0 { high } else { low }) };
        for _ in 0..5 { tap.hear(&wave(3277, -3277)) }
        assert!((tap.take_rms().unwrap() - 0.1).abs() < 1e-3);
        tap.hear(&wave(5000, 5000));
        assert_eq!(tap.take_rms(), Some(0.), "a constant is no sound");
        tap.hear(&wave(i16::MAX, i16::MIN));
        assert!((tap.take_rms().unwrap() - 1.).abs() < 1e-3);
        // Nobody asks for a minute: the loud beginning is forgotten, and nothing runs over.
        for _ in 0..50 { tap.hear(&wave(i16::MAX, i16::MIN)) }
        for _ in 0..3000 { tap.hear(&wave(327, -327)) }
        assert!((tap.take_rms().unwrap() - 0.01).abs() < 1e-3);
    }

    fn face_at(x: f32) -> FaceBox {
        FaceBox { x1: x - 0.1, y1: 0.25, x2: x + 0.1, y2: 0.59, score: 0.9 }
    }

    fn sight(at_ms: u32, x: f32, is_talking: bool) -> Observation {
        let verdict = LipVerdict { score: 0.8, is_talking, had_speech: true };
        Observation::new(at_ms, 4. / 3., false, [Seen { id: 7, face: face_at(x), verdict }])
    }

    #[test]
    fn a_sight_crosses_the_cores_unchanged() {
        let quiet = LipVerdict { score: 0., is_talking: false, had_speech: false };
        let many = (1..=4).map(|id| Seen { id: id * 9999, face: face_at(id as f32 / 5.), verdict: if id == 2 { quiet } else { LipVerdict { score: 0.5, is_talking: id == 3, had_speech: true } } });
        for seen in [Observation::new(u32::MAX, 1.5, true, many), Observation::new(0, 1., false, []), sight(5, 0.4, true)] {
            assert_eq!(from_words(&to_words(&seen)), seen);
        }
        let status = ReflexStatus { phase: Phase::Scanning, face: Some(sight(1, 0.5, true).faces()[0]), lip_talking: true, hears_speech: false, faces: 1, head_rad: [-0.75, f32::NAN] };
        let Ok(Some((Message::FaceReflex(told), REFLEX_FRAME))) = Message::decode(&to_frame(&status)) else { panic!("no reflex") };
        let face = told.face.unwrap();
        assert!(face.x.abs_diff(32768) < 9 && face.y.abs_diff(27525) < 9 && face.width.abs_diff(13107) < 9 && face.height.abs_diff(22282) < 9, "{face:?}");
        assert_eq!((told.phase, told.lip_score, told.yaw_mrad, told.pitch_mrad, told.lip_talking), (ReflexPhase::Scanning, 204, -750, 0, true));
    }

    /// Finds the same face in every picture, and checks that it got a picture.
    struct Drawn;
    impl FaceFinder for Drawn {
        fn find(&mut self, y: &[u8], uv: &[u8], width: usize, height: usize) -> Faces {
            assert_eq!((y.len(), uv.len()), (width * height, width * height / 2));
            [face_at(0.5)].into_iter().collect()
        }
    }

    /// A face whose mouth opens and closes with the sound.
    #[test]
    fn the_watcher_sees_who_speaks() {
        let (mut bridge, frames, mic) = (Bridge::new(), Box::new(FrameTap::new()), MicTap::new());
        let (_, mut end) = bridge.split();
        let eyes = end.take_eyes().unwrap();
        assert!(end.take_eyes().is_none(), "once");
        let mut watcher = Watcher::new(Drawn, eyes, &frames, &mic).ok().unwrap();
        assert!(watcher.look().is_none() && end.take_sight().is_none());
        let mut seen = None;
        for i in 0..12u32 {
            let open = i % 4 / 2 == 1;
            let y: Vec<u8> = (0..320 * 240).map(|at| if open && (120..200).contains(&(at % 320)) && (110..138).contains(&(at / 320)) { 60 } else { 160 }).collect();
            let loud = if open || i % 4 == 0 { 4000 } else { 100 };
            let sound: [i16; 320] = core::array::from_fn(|i| if i % 2 == 0 { loud } else { -loud });
            for _ in 0..3 { mic.hear(&sound) }
            assert!(frames.offer(1000 + i * 66, &nv12(&(y, vec![128; 320 * 120]), 320, 240, 320)));
            seen = watcher.look();
            assert_eq!(end.take_sight(), seen);
        }
        let seen = seen.unwrap();
        assert!(seen.at_ms == 1726 && seen.faces()[0].verdict.is_talking, "{seen:?}");
        // While the head turns fast nothing is compared.
        end.tell_head_speed(1.);
        for i in 12..24 {
            let still = (vec![if i % 2 == 0 { 10 } else { 200 }; 320 * 240], vec![128; 320 * 120]);
            assert!(frames.offer(1000 + i * 66, &nv12(&still, 320, 240, 320)));
            watcher.look().unwrap();
        }
        assert!(!end.take_sight().unwrap().faces()[0].verdict.is_talking);
    }

    /// Fifteen servos that are at once where they are told to be.
    struct Servos {
        tables: [[u8; 256]; SERVOS],
        reply: VecDeque<u8>,
    }

    impl Servos {
        fn new() -> Self {
            let mut table = [0; 256];
            let mut set = |at: u16, data: &[u8]| table[usize::from(at)..][..data.len()].copy_from_slice(data);
            set(xl330::MODEL_NUMBER, &xl330::MODEL.to_le_bytes());
            set(xl330::OPERATING_MODE, &[3]);
            set(xl330::SECONDARY_ID, &[255]);
            set(xl330::MAX_POSITION_LIMIT, &4095u32.to_le_bytes());
            set(xl330::SHUTDOWN, &[53]);
            set(xl330::PRESENT_POSITION, &xl330::CENTRE.to_le_bytes());
            set(xl330::PRESENT_VOLTAGE, &50u16.to_le_bytes());
            set(xl330::PRESENT_TEMP, &[30]);
            Self { tables: [table; SERVOS], reply: VecDeque::new() }
        }

        fn answer(&mut self, id: u8, data: &[u8]) {
            let mut bytes = [&packet::HEADER[..], &[id], &(data.len() as u16 + 4).to_le_bytes(), &[0x55, 0], data].concat();
            bytes.extend(crc16(0, &bytes).to_le_bytes());
            self.reply.extend(bytes);
        }

        /// From the standing pose.
        fn joint(&self, servo: Servo) -> f32 {
            let at = &self.tables[servo as usize][usize::from(xl330::PRESENT_POSITION)..];
            place(servo).to_radians(i32::from_le_bytes(*at.first_chunk().unwrap())) - STANDING.get(servo as usize).unwrap_or(&0.)
        }
    }

    struct Line<'a>(&'a RefCell<Servos>);
    impl HalfDuplexSerial for Line<'_> {
        type Error = ();

        fn write_all(&mut self, bytes: &[u8]) -> Result<(), ()> {
            let (mut servos, mut copy) = (self.0.borrow_mut(), bytes.to_vec());
            let request = packet::decode(&mut copy).unwrap();
            let (id, p) = (request.id, request.params);
            let word = |at: usize| usize::from(u16::from_le_bytes([p[at], p[at + 1]]));
            let table = |id: u8| usize::from(id) - 1;
            match request.instruction {
                0x01 => {
                    let data = [0, 1, 6].map(|at| servos.tables[table(id)][at]);
                    servos.answer(id, &data);
                }
                0x02 => {
                    let data = servos.tables[table(id)][word(0)..][..word(2)].to_vec();
                    servos.answer(id, &data);
                }
                0x03 => {
                    let goal = word(0) == usize::from(xl330::GOAL_POSITION);
                    for at in [Some(word(0)), goal.then_some(usize::from(xl330::PRESENT_POSITION))].into_iter().flatten() {
                        servos.tables[table(id)][at..][..p.len() - 2].copy_from_slice(&p[2..]);
                    }
                    servos.answer(id, &[]);
                }
                0x82 => for &id in &p[4..] {
                    let data = servos.tables[table(id)][word(0)..][..word(2)].to_vec();
                    servos.answer(id, &data);
                },
                other => panic!("instruction {other:#x}"),
            }
            Ok(())
        }

        fn read_byte_timeout(&mut self, _: u32) -> Result<Option<u8>, ()> {
            Ok(self.0.borrow_mut().reply.pop_front())
        }

        fn flush_rx(&mut self) -> Result<(), ()> {
            self.0.borrow_mut().reply.clear();
            Ok(())
        }
    }

    fn place(servo: Servo) -> ServoConfig {
        ServoConfig {
            id: servo as u8 + 1, reversed: false, drive_mode_reversed: false, homing_offset: 0, zero_steps: xl330::CENTRE,
            min_rad: if servo == Servo::Beak { 0. } else { -1.5 }, max_rad: 1.5, max_rad_s: 8.,
        }
    }

    #[derive(Debug)]
    struct Board;
    impl MotionBoard for Board {
        fn sense(&mut self, _: u64) -> Senses {
            Senses::default()
        }
    }

    #[derive(Default)]
    struct Link {
        to_duck: VecDeque<Vec<u8>>,
        state: Option<RobotState>,
        reflexes: Vec<FaceReflexState>,
        refused: Vec<u8>,
    }
    impl DuckTransport for Link {
        fn is_up(&self) -> bool {
            true
        }
        fn receive(&mut self, take: &mut dyn FnMut(&Endpoint, &[u8])) -> bool {
            self.to_duck.pop_front().map(|datagram| take(&Endpoint::new([2; 6], [192, 0, 2, 1], 5000), &datagram)).is_some()
        }
        fn send(&mut self, _: &Endpoint, datagram: &[u8]) -> bool {
            match Message::decode(datagram).unwrap().unwrap().0 {
                Message::State(state) => self.state = Some(state),
                Message::FaceReflex(reflex) => self.reflexes.push(reflex),
                Message::Refused(kind) => self.refused.push(kind),
                other => panic!("{other:?}"),
            }
            true
        }
    }

    struct Duck<'a> {
        motion: MotionCore<'a, Line<'a>, NoBodyImu, Board>,
        io: IoCore<'a>,
        eyes: Eyes<'a>,
        servos: &'a RefCell<Servos>,
        link: Link,
        now_us: u64,
        /// Where a face is, as an angle to the robot's left, and whether its lips move.
        face: Option<(f32, bool)>,
    }

    impl Duck<'_> {
        /// One step of both cores, and a picture in every fifth.
        fn step(&mut self, say: Option<Message>) {
            self.now_us += 20_000;
            let mut datagram = vec![0; 64];
            let len = say.map_or(0, |message| message.encode_into(&mut datagram).unwrap());
            datagram.truncate(len);
            self.link.to_duck.push_back(datagram);
            let now_ms = (self.now_us / 1000) as u32;
            if let Some((angle, talks)) = self.face.filter(|_| now_ms % 100 == 0) {
                // The reflex's own camera, with half a view of 0.488 as a slope.
                let x = 0.5 - (angle - self.yaw()).tan() / (2. * 0.488 * 4. / 3.);
                let seen = if (0.0..1.0).contains(&x) { sight(now_ms, x, talks) } else { Observation::new(now_ms, 4. / 3., false, []) };
                self.eyes.show(&seen);
            }
            self.io.poll(self.now_us, &mut [&mut self.link], &mut NoAudio, &mut NoCamera);
            self.motion.tick(|| self.now_us);
            self.io.poll(self.now_us, &mut [&mut self.link], &mut NoAudio, &mut NoCamera);
        }

        fn steps(&mut self, count: usize) {
            for _ in 0..count { self.step(None) }
        }

        fn yaw(&self) -> f32 {
            self.servos.borrow().joint(Servo::HeadYaw)
        }

        fn mode(&self) -> WireMode {
            self.link.state.unwrap().mode
        }
    }

    fn with_duck(test: impl FnOnce(Duck)) {
        let (mut bridge, servos) = (Bridge::new(), RefCell::new(Servos::new()));
        let (io, mut end): (_, MotionEnd) = bridge.split();
        let eyes = end.take_eyes().unwrap();
        let map = ServoMap::new(Servo::ALL.map(place)).unwrap();
        let Ok(motion) = MotionCore::new(DxlBus::new(Line(&servos), BusConfig::default()), map, Config::default(), NoBodyImu, Board, end) else { panic!("no motion") };
        let mut duck = Duck { motion, io: IoCore::new(io), eyes, servos: &servos, link: Link::default(), now_us: 1_000_000, face: None };
        duck.steps(3);
        duck.step(Some(Message::Init));
        duck.steps(250);
        assert_eq!(duck.mode(), WireMode::Idle);
        test(duck);
    }

    #[test]
    fn the_head_follows_a_face_and_yields_to_the_driver() {
        with_duck(|mut duck| {
            let legs = |duck: &Duck| Servo::ALL.map(|servo| if matches!(servo, Servo::HeadYaw | Servo::HeadPitch) { 0. } else { duck.servos.borrow().joint(servo) });
            let still = legs(&duck);
            duck.step(Some(Message::WakeScan));
            duck.steps(2);
            assert_eq!(duck.link.refused, [kind::WAKE_SCAN], "it has no eyes yet");
            duck.face = Some((0.4, false));
            duck.steps(150);
            assert!((duck.yaw() - 0.4).abs() < 0.08, "{}", duck.yaw());
            assert_eq!(legs(&duck), still, "nothing else moves");
            let told = duck.link.reflexes.last().unwrap();
            assert!(told.phase == ReflexPhase::Tracking && told.face.is_some() && (told.yaw_mrad - 400).abs() < 80, "{told:?}");

            // To stand still, or to speak, takes nothing away.
            for _ in 0..20 { duck.step(Some(Message::Drive([0.; 3]))) }
            duck.step(Some(Message::Beak(0.4)));
            duck.steps(10);
            assert!(duck.yaw() > 0.3);
            // The driver's own pose holds for as long as the reflex keeps away, and then it looks at the face again.
            duck.step(Some(Message::Head([0., 0., -0.1, 0.])));
            duck.steps(60);
            assert!((duck.yaw() + 0.1).abs() < 0.01, "{}", duck.yaw());
            duck.steps(250);
            assert!(duck.yaw() > 0.3, "{}", duck.yaw());
            // Another command that moves the duck finds the head in the middle.
            duck.step(Some(Message::BodyPose([0.; 3])));
            duck.steps(40);
            assert!(duck.yaw().abs() < 0.01, "{}", duck.yaw());
        });
    }

    #[test]
    fn a_call_waits_until_the_driver_has_let_go_of_the_head() {
        with_duck(|mut duck| {
            duck.face = Some((0., false));
            duck.steps(60);
            duck.step(Some(Message::Head([0., 0., -0.1, 0.])));
            duck.steps(20);
            duck.step(Some(Message::WakeScan));
            // 3 s since the driver's word are not over yet.
            for _ in 0..120 {
                duck.step(None);
                assert!((duck.yaw() + 0.1).abs() < 0.01, "{}", duck.yaw());
            }
            assert_eq!(duck.link.reflexes.last().unwrap().phase, ReflexPhase::Scanning, "the app is told that it is about to");
            duck.steps(60);
            assert!((duck.yaw() + 0.1).abs() > 0.2 && duck.link.refused.is_empty(), "{}", duck.yaw());
            // A driver who goes on posing it ends the search.
            duck.step(Some(Message::Head([0., 0., 0.1, 0.])));
            duck.steps(100);
            assert!((duck.yaw() - 0.1).abs() < 0.01, "{}", duck.yaw());
        });
    }

    #[test]
    fn a_call_from_somebody_else_makes_it_look_for_them() {
        with_duck(|mut duck| {
            duck.face = Some((0., false));
            duck.steps(60);
            assert!(duck.link.reflexes.is_empty(), "a driver that never called may not know the message");
            duck.step(Some(Message::WakeScan));
            duck.steps(60);
            assert!(duck.yaw().abs() > 0.2, "whoever it looked at kept still: {}", duck.yaw());
            assert!(duck.link.reflexes.iter().any(|told| told.phase == ReflexPhase::Scanning));
            // No more than ten a second.
            assert!((8..=14).contains(&duck.link.reflexes.len()), "{}", duck.link.reflexes.len());
            duck.face = Some((duck.yaw(), true));
            duck.steps(60);
            let told = duck.link.reflexes.last().unwrap();
            assert!(told.phase == ReflexPhase::Tracking && told.lip_talking, "{told:?}");

            // A stop ends it, and the head stays where it is.
            let pushing = |duck: &Duck| duck.servos.borrow().tables.iter().filter(|table| table[usize::from(xl330::TORQUE_ENABLE)] != 0).count();
            assert_eq!(pushing(&duck), SERVOS);
            duck.step(Some(Message::EStop));
            let yaw = duck.yaw();
            duck.link.refused.clear();
            duck.steps(10);
            duck.step(Some(Message::WakeScan));
            duck.steps(200);
            assert_eq!((pushing(&duck), duck.yaw(), &duck.link.refused[..]), (0, yaw, &[kind::WAKE_SCAN][..]));
            assert_eq!(duck.link.reflexes.last().unwrap().phase, ReflexPhase::Idle);
        });
    }
}
