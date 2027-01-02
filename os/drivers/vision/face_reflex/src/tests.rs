use crate::math::{angle_of, exp_f32};
use crate::test_onnx::{draw, nv12};
use crate::*;
use std::{vec, vec::Vec};

#[test]
fn the_small_functions_agree_with_std() {
    for i in -8800..=8870 {
        let x = i as f32 * 0.01;
        assert!((exp_f32(x) - x.exp()).abs() <= x.exp() * 3e-7 || x < -87., "{x}");
        assert!((sqrt_f32(x.abs()) - x.abs().sqrt()).abs() <= x.abs().sqrt() * 2e-7, "{x}");
        assert!(x.abs() > 1. || (angle_of(x) - x.atan()).abs() < 0.006, "{x}");
    }
    assert!(exp_f32(f32::NAN).is_nan() && exp_f32(f32::INFINITY) == f32::INFINITY && exp_f32(f32::NEG_INFINITY) == 0.);
    assert!(sqrt_f32(-1.) == 0. && sqrt_f32(f32::NAN) == 0. && sqrt_f32(f32::INFINITY) == f32::INFINITY);
}

// ---- Lips ----

const WIDTH: usize = 320;
const HEIGHT: usize = 240;
const PICTURE_MS: u32 = 66;

/// How loud speech is at each picture, 0 to 1: syllables with pauses between.
fn voice(picture: u32) -> f32 {
    [0.1, 0.8, 1., 0.3, 0., 0.7, 0.9, 0.2][picture as usize % 8]
}

fn box_of([x, y, size]: [f32; 3]) -> FaceBox {
    let (width, height) = (WIDTH as f32, HEIGHT as f32);
    FaceBox { x1: (x - 0.38 * size) / width, y1: (y - 0.47 * size) / height, x2: (x + 0.38 * size) / width, y2: (y + 0.57 * size) / height, score: 0.9 }
}

/// Shows one face for `pictures`, and returns the verdict on it at the end. `place`, `open` and `light` are the face's
/// place, how far its mouth is open and how bright the picture is. The box trembles a little, as the finder's does.
fn watch(pictures: u32, place: impl Fn(u32) -> [f32; 3], open: impl Fn(u32) -> f32, light: impl Fn(u32) -> f32, sound: impl Fn(u32) -> Option<f32>) -> LipVerdict {
    let mut tracker = LipSyncTracker::default();
    let mut rgb = vec![0; WIDTH * HEIGHT * 3];
    let (mut verdict, mut id) = (LipVerdict::default(), 0);
    for i in 0..pictures {
        rgb.fill(127);
        draw(&mut rgb, WIDTH, place(i), open(i));
        rgb.iter_mut().for_each(|v| *v = (f32::from(*v) * light(i)) as u8);
        let (y, _) = nv12(&rgb, WIDTH);
        let tremble = |k: u32| ((i * 7 + k * 3) % 5) as f32 * 0.5 - 1.;
        let [cx, cy, size] = place(i);
        let seen = tracker.update(i * PICTURE_MS, (&y, WIDTH, HEIGHT), &[box_of([cx + tremble(0), cy + tremble(1), size + tremble(2)])], sound(i), 0.);
        let [face] = seen.faces() else { panic!("{seen:?}") };
        assert!(id == 0 || id == face.id, "the same face");
        (verdict, id) = (face.verdict, face.id);
        assert_eq!(tracker.evaluate_speaker(id, lip_sync::VERDICT_MS), verdict);
    }
    verdict
}

const FACE: fn(u32) -> [f32; 3] = |_| [160., 120., 110.];
const LOUD: fn(u32) -> Option<f32> = |i| Some(0.002 + 0.08 * voice(i));
const QUIET: fn(u32) -> Option<f32> = |_| Some(0.002);
const SHUT: fn(u32) -> f32 = |_| 0.;
const STEADY: fn(u32) -> f32 = |_| 1.;

#[test]
fn lips_that_move_with_the_sound_speak() {
    let speaks = watch(20, FACE, voice, STEADY, LOUD);
    assert!(speaks.is_talking && speaks.had_speech && speaks.score > 0.6, "{speaks:?}");
    // The picture comes up to two later than the sound.
    for late in 1..=2 {
        let speaks = watch(20, FACE, |i| voice(i.saturating_sub(late)), STEADY, LOUD);
        assert!(speaks.is_talking && speaks.score > 0.6, "{late} late: {speaks:?}");
    }
    // Further away.
    let speaks = watch(20, |_| [100., 80., 50.], voice, STEADY, LOUD);
    assert!(speaks.is_talking, "{speaks:?}");
    // Without a microphone the lips alone must do.
    let speaks = watch(20, FACE, voice, STEADY, |_| None);
    assert!(speaks.is_talking && !speaks.had_speech, "{speaks:?}");
}

#[test]
fn still_lips_silence_and_a_single_twitch_are_no_speech() {
    let still = watch(20, FACE, SHUT, STEADY, LOUD);
    assert!(!still.is_talking && still.had_speech, "somebody else speaks: {still:?}");
    let chews = watch(20, FACE, voice, STEADY, QUIET);
    assert!(!chews.is_talking && !chews.had_speech && chews.score == 0., "{chews:?}");
    let yawns = watch(20, FACE, |i| if i >= 15 { 1. } else { 0. }, STEADY, |_| Some(0.08));
    assert!(!yawns.is_talking, "{yawns:?}");
}

/// The forehead changes as much as the mouth.
#[test]
fn a_swaying_head_and_flickering_light_are_no_speech() {
    for by in [0.5, 1., 2., 4., 8.] {
        let sways = watch(24, |i| [160. + by * [0., 1., 0., -1.][i as usize % 4], 120. + by * 0.5 * [1., -1.][i as usize % 2], 110.], SHUT, STEADY, LOUD);
        assert!(!sways.is_talking, "{by}: {sways:?}");
    }
    let flickers = watch(24, FACE, SHUT, |i| [1., 0.7, 0.85][i as usize % 3], LOUD);
    assert!(!flickers.is_talking, "{flickers:?}");
}

#[test]
fn faces_keep_their_tracks_and_a_turning_camera_tells_nothing() {
    let (mut tracker, y) = (LipSyncTracker::default(), vec![100; WIDTH * HEIGHT]);
    let picture = (&y[..], WIDTH, HEIGHT);
    let (left, right) = (box_of([80., 120., 60.]), box_of([240., 120., 60.]));
    let ids = |seen: &Observation| seen.faces().iter().map(|face| (face.id, face.face)).collect::<Vec<_>>();
    let first = ids(&tracker.update(0, picture, &[left, right], None, 0.));
    assert_eq!(first, [(1, left), (2, right)]);
    // In another order, and moved by half a face.
    let moved = box_of([265., 120., 60.]);
    assert_eq!(ids(&tracker.update(66, picture, &[moved, left], None, 1.)), [(1, left), (2, moved)]);
    assert_eq!(ids(&tracker.update(132, picture, &[left], None, 0.)), [(1, left)]);
    // Gone for too long, and then a crowd, of which the first four have room.
    assert_eq!(ids(&tracker.update(1500, picture, &[moved], None, 0.)).len(), 1);
    assert_eq!(tracker.evaluate_speaker(1, 600), LipVerdict::default());
    let crowd: [FaceBox; 6] = std::array::from_fn(|i| box_of([30. + 50. * i as f32, 120., 30.]));
    assert_eq!(tracker.update(1600, picture, &crowd, None, 0.).faces().len(), MAX_TRACKS);
    // A picture of another size than it says, and boxes that are none.
    assert!(tracker.update(1700, (&y, WIDTH, HEIGHT + 1), &crowd, Some(f32::NAN), f32::NAN).faces().is_empty());
    let odd = [f32::NAN, f32::INFINITY, -5., 9.].map(|v| FaceBox { x1: v, y1: v, x2: 1., y2: v, score: v });
    tracker.update(1800, picture, &odd, Some(-1.), 0.);
}

// ---- Gaze ----

const HALF_VIEW: [f32; 2] = [0.488 * 4. / 3., 0.488];

struct Person {
    yaw: f32,
    pitch: f32,
    /// Speaks from and until, ms.
    talks: [u32; 2],
}

/// A head that follows its commands with a servo's delay, and eyes that see 10 pictures a second and take 160 ms.
struct Stage {
    reflex: ActiveSpeakerReflex,
    people: Vec<Person>,
    now_ms: u32,
    head: [f32; 2],
    way: Vec<[f32; 2]>,
    commands: Vec<Option<[f32; 4]>>,
}

const SEEN_LATE_MS: u32 = 160;

impl Stage {
    fn new(people: &[(f32, f32)]) -> Self {
        let people = people.iter().map(|(yaw, pitch)| Person { yaw: *yaw, pitch: *pitch, talks: [0; 2] }).collect();
        Self { reflex: ActiveSpeakerReflex::new(ReflexConfig::default()), people, now_ms: 10_000, head: [0.; 2], way: vec![], commands: vec![] }
    }

    fn see(&mut self) {
        let Some(at) = self.way.len().checked_sub(1 + SEEN_LATE_MS as usize / 20) else { return };
        let (head, at_ms) = (self.way[at], self.now_ms - SEEN_LATE_MS);
        let faces = self.people.iter().enumerate().filter_map(|(i, person)| {
            let x = 0.5 - (person.yaw - head[0]).tan() / HALF_VIEW[0] / 2.;
            let y = 0.5 + (person.pitch - head[1]).tan() / HALF_VIEW[1] / 2.;
            let talks = (person.talks[0]..person.talks[1]).contains(&at_ms);
            let verdict = LipVerdict { score: if talks { 0.9 } else { 0. }, is_talking: talks, had_speech: talks };
            let face = FaceBox { x1: x - 0.07, y1: y - 0.12, x2: x + 0.07, y2: y + 0.12, score: 0.9 };
            ((0.03..0.97).contains(&x) && (0.03..0.97).contains(&y)).then_some(Seen { id: i as u16 + 1, face, verdict })
        });
        let hears = self.people.iter().any(|person| (person.talks[0]..person.talks[1]).contains(&at_ms));
        self.reflex.observe(&Observation::new(at_ms, 4. / 3., hears, faces.collect::<Vec<_>>()));
    }

    fn run(&mut self, ms: u32) {
        for _ in 0..ms / 20 {
            self.now_ms += 20;
            self.way.push(self.head);
            if self.now_ms % 100 == 0 { self.see() }
            let command = self.reflex.step(self.now_ms, self.head);
            if let Some([neck, pitch, yaw, roll]) = command {
                assert!(neck == 0. && roll == 0. && yaw.abs() <= gaze::MOST_TURN[0] && pitch.abs() <= gaze::MOST_TURN[1]);
                let before = self.commands.iter().rev().flatten().next().filter(|_| self.commands.last().is_some_and(Option::is_some));
                if let Some(before) = before { assert!((yaw - before[2]).abs() < 0.03 && (pitch - before[1]).abs() < 0.03, "no jump at {}", self.now_ms) }
                for (head, to) in self.head.iter_mut().zip([yaw, pitch]) { *head += (to - *head) * 0.4 }
            }
            self.commands.push(command);
        }
    }

    fn phase(&self) -> Phase { self.reflex.status().phase }
    fn looks_at(&self) -> Option<u16> { self.reflex.status().face.map(|face| face.id) }

    /// The robot is called now. Who `calls` spoke until half a second ago: the name is recognised late.
    fn call(&mut self, calls: Option<usize>) {
        if let Some(i) = calls { self.people[i].talks = [self.now_ms - 900, self.now_ms] }
        self.run(500);
        self.reflex.on_wake_word(self.now_ms);
    }
}

#[test]
fn the_head_turns_to_a_face_without_swinging_and_back_once_it_is_gone() {
    let mut stage = Stage::new(&[(0.45, -0.2)]);
    stage.run(2000);
    assert_eq!((stage.phase(), stage.looks_at()), (Phase::Tracking, Some(1)));
    // With the aim above the middle, the face's own bearing is a little below the head's.
    let [yaw, pitch] = stage.head;
    assert!((yaw - 0.45).abs() < 0.08 && (pitch + 0.13).abs() < 0.08, "{yaw} {pitch}");
    assert!(stage.way.iter().all(|head| head[0] < 0.45 + 0.05), "never past it");
    let rests = stage.head;
    stage.run(2000);
    assert!(stage.head.iter().zip(rests).all(|(a, b)| (a - b).abs() < 0.01), "still, once there");
    stage.people.clear();
    stage.run(4000);
    assert_eq!((stage.phase(), stage.commands.last()), (Phase::Idle, Some(&None)));
    assert!(stage.head.iter().all(|v| v.abs() < 0.02), "{:?}", stage.head);
}

#[test]
fn called_by_the_face_it_looks_at_it_stays_and_lifts_its_head() {
    let mut stage = Stage::new(&[(0.1, 0.), (0.6, 0.)]);
    stage.run(1500);
    let (looked_at, pitch) = (stage.looks_at().unwrap(), stage.head[1]);
    stage.call(Some(usize::from(looked_at) - 1));
    stage.run(300);
    let status = stage.reflex.status();
    assert!(status.phase == Phase::Tracking && status.lip_talking && stage.looks_at() == Some(looked_at), "{status:?}");
    assert!(stage.head[1] < pitch - 0.04, "{} from {pitch}", stage.head[1]);
    stage.run(2000);
    assert!((stage.head[1] - pitch).abs() < 0.03 && stage.looks_at() == Some(looked_at));
}

/// Whoever it looks at kept still, so somebody else called: out of sight, or right beside them.
#[test]
fn called_by_somebody_else_it_looks_for_them() {
    for other in [-0.9, 1., 0.25] {
        let mut stage = Stage::new(&[(0., 0.)]);
        stage.run(1000);
        assert_eq!(stage.looks_at(), Some(1));
        stage.people.push(Person { yaw: other, pitch: -0.05, talks: [0; 2] });
        stage.call(Some(1));
        stage.run(100);
        if other.abs() > 0.5 { assert_eq!(stage.phase(), Phase::Scanning, "{other}") }
        stage.run(3800);
        assert_eq!((stage.phase(), stage.looks_at()), (Phase::Tracking, Some(2)), "{other}");
        assert!((stage.head[0] - other.clamp(-0.8, 0.8)).abs() < 0.08, "{other}: {}", stage.head[0]);
    }
}

#[test]
fn with_nobody_else_there_it_comes_back_to_the_first() {
    let mut stage = Stage::new(&[(-0.2, 0.)]);
    stage.run(1000);
    stage.call(None);
    stage.run(100);
    let status = stage.reflex.status();
    assert!(status.phase == Phase::Scanning && !status.lip_talking, "{status:?}");
    let start = stage.way.len();
    stage.run(8000);
    let swept = &stage.way[start..];
    assert!(swept.iter().any(|head| head[0] < -0.65) && swept.iter().any(|head| head[0] > 0.65), "both sides");
    assert_eq!((stage.phase(), stage.looks_at()), (Phase::Tracking, Some(1)));
}

#[test]
fn with_nobody_in_sight_a_call_starts_a_scan_that_ends() {
    let mut stage = Stage::new(&[]);
    stage.run(500);
    assert!(stage.commands.iter().all(Option::is_none), "nobody asked for anything");
    stage.reflex.on_wake_word(stage.now_ms);
    stage.run(40);
    assert_eq!(stage.phase(), Phase::Scanning);
    stage.run(9000);
    assert_eq!((stage.phase(), stage.commands.last()), (Phase::Idle, Some(&None)));
}

/// Somebody who was left out counts again as soon as they talk.
#[test]
fn a_dismissed_face_that_talks_is_looked_at_again() {
    let mut stage = Stage::new(&[(0., 0.)]);
    stage.run(1000);
    stage.call(None);
    stage.run(60);
    assert_eq!(stage.phase(), Phase::Scanning);
    stage.people[0].talks = [stage.now_ms, stage.now_ms + 2000];
    stage.run(400);
    assert_eq!((stage.phase(), stage.looks_at()), (Phase::Tracking, Some(1)));
}

#[test]
fn whoever_moves_the_head_themselves_has_it() {
    let mut stage = Stage::new(&[(0.5, 0.)]);
    stage.run(300);
    stage.reflex.yield_to_manual(stage.now_ms);
    let start = stage.commands.len();
    stage.run(2960);
    assert!(stage.commands[start..].iter().all(Option::is_none));
    stage.run(200);
    assert_eq!(stage.phase(), Phase::Tracking, "after a while it goes on");
    // A call waits for that, and then goes to the one who spoke, or looks for them.
    for (calls, phase) in [(Some(0), Phase::Tracking), (None, Phase::Scanning)] {
        stage.run(3000);
        stage.reflex.yield_to_manual(stage.now_ms);
        let start = stage.commands.len();
        stage.call(calls);
        stage.run(2460);
        assert_eq!((stage.phase(), stage.reflex.status().lip_talking), (phase, calls.is_some()));
        assert!(stage.commands[start..].iter().all(Option::is_none));
        stage.run(200);
        assert!(stage.phase() == phase && stage.commands.last().unwrap().is_some());
    }
}

#[test]
fn without_pictures_it_moves_nothing() {
    let mut reflex = ActiveSpeakerReflex::new(ReflexConfig::default());
    reflex.on_wake_word(0);
    assert!((0..100).all(|i| reflex.step(i * 20, [0.3; 2]).is_none()) && !reflex.can_see(0));
    // They end while it turns.
    let mut stage = Stage::new(&[(0.5, 0.)]);
    stage.run(600);
    assert!(stage.commands.last().unwrap().is_some());
    for i in 0..60 { stage.reflex.step(stage.now_ms + 20 + i * 20, stage.head); }
    assert_eq!((stage.reflex.step(stage.now_ms + 1240, stage.head), stage.phase()), (None, Phase::Idle));
}

#[test]
fn speech_alone_wakes_it_only_if_it_may() {
    for may in [false, true] {
        let mut stage = Stage::new(&[(0., 0.), (1., 0.)]);
        stage.reflex = ActiveSpeakerReflex::new(ReflexConfig { wakes_on_speech: may, ..ReflexConfig::default() });
        stage.run(1000);
        stage.people[1].talks = [stage.now_ms, stage.now_ms + 4000];
        stage.run(4000);
        assert_eq!(stage.looks_at(), Some(if may { 2 } else { 1 }), "{may}");
    }
}

#[test]
fn the_clock_may_wrap_and_angles_that_are_none_do_no_harm() {
    let mut stage = Stage::new(&[(0.4, 0.)]);
    stage.now_ms = (u32::MAX - 500) / 100 * 100;
    for _ in 0..100 {
        stage.now_ms = stage.now_ms.wrapping_add(20);
        let seen = Seen { id: 1, face: box_of([60., 100., 60.]), verdict: LipVerdict::default() };
        stage.reflex.observe(&Observation::new(stage.now_ms, 4. / 3., false, [seen]));
        assert!(stage.reflex.step(stage.now_ms, [f32::NAN, f32::INFINITY]).unwrap().iter().all(|v| v.is_finite()));
    }
    assert_eq!(stage.phase(), Phase::Tracking);
}

/// Two drawn people side by side, from the pictures to the head: the one that it does not look at calls.
#[test]
fn from_pictures_and_sound_to_the_one_who_spoke() {
    let (mut tracker, mut reflex) = (LipSyncTracker::default(), ActiveSpeakerReflex::new(ReflexConfig::default()));
    // The first is nearer, so that the head looks there.
    let (near, far) = ([95., 110., 110.], [245., 110., 90.]);
    let (mut left, mut right) = (vec![127; WIDTH * HEIGHT * 3], vec![127; WIDTH * HEIGHT * 3]);
    let mut looked_at = Vec::new();
    for i in 0..30u32 {
        let now_ms = 5000 + i * PICTURE_MS;
        draw(&mut left, WIDTH, near, 0.);
        draw(&mut right, WIDTH, far, if i >= 10 { voice(i) } else { 0. });
        let mut rgb = left.clone();
        for (row, other) in rgb.chunks_exact_mut(WIDTH * 3).zip(right.chunks_exact(WIDTH * 3)) { row[WIDTH / 2 * 3..].copy_from_slice(&other[WIDTH / 2 * 3..]) }
        let (y, _) = nv12(&rgb, WIDTH);
        let sound = if i >= 10 { 0.08 * voice(i) } else { 0.001 };
        reflex.observe(&tracker.update(now_ms, (&y, WIDTH, HEIGHT), &[box_of(near), box_of(far)], Some(sound), 0.));
        if i == 26 { reflex.on_wake_word(now_ms) }
        // The head stands still here: the pictures do.
        reflex.step(now_ms, [0.; 2]);
        looked_at.push(reflex.status().face.map_or(0, |face| face.id));
    }
    assert_eq!((looked_at[20], looked_at[29]), (1, 2), "{looked_at:?}");
    assert!(reflex.status().lip_talking);
}
