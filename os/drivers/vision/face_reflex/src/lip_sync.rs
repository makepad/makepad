//! Whose lips move with the sound. Each face keeps its place from picture to picture, a small patch of its mouth and
//! one of its forehead. What changes in the mouth's patch and not in the forehead's is the lips: a head that sways, or
//! light that flickers, changes both.
//!
//! Patches are only compared at the same place. That stays until the face has clearly moved, as the finder's box
//! trembles by more than lips move; the picture after a move starts anew.

use crate::math::sqrt_f32;
use crate::ultraface::FaceBox;

pub const MAX_TRACKS: usize = 4;
/// Pictures that a track remembers: two seconds at 15 a second.
pub const HISTORY: usize = 32;
/// The time that [`Seen::verdict`] is about.
pub const VERDICT_MS: u32 = 600;
/// A face that was not seen for so long is another one when it comes back.
pub const LOST_MS: u32 = 1000;

const COLUMNS: usize = 16;
const ROWS: usize = 8;
type Patch = [f32; COLUMNS * ROWS];
/// Left, top, right and bottom in shares of the face's box.
const MOUTH: [f32; 4] = [0.25, 0.62, 0.75, 0.90];
const FOREHEAD: [f32; 4] = [0.25, 0.12, 0.75, 0.36];
/// Pixels looked at along each side of a patch's cell, at most. A near face costs no more than a far one.
const PROBES: usize = 4;
/// Less light than this tells nothing about its changes.
const DARK: f32 = 16.;

/// How far a box may be from where the patches are, in shares of its width, and how much larger or smaller.
const STAYS: f32 = 0.06;
const STAYS_SIZE: f32 = 0.12;
/// A camera that turns faster blurs the picture, rad/s.
const BLURS_RAD_S: f32 = 0.35;
/// Pictures further apart than this are not compared.
const APART_MS: u32 = 300;
/// A box is of the same face if they share so much, or if its middle moved by less than this share of its width.
const SAME_OVERLAP: f32 = 0.25;
const SAME_MIDDLE: f32 = 0.8;

/// What the forehead's change counts for against the mouth's.
const REFERENCE: f32 = 1.15;
/// ESTIMATE, all four, from drawn faces: measure them on the robot. The least mean motion of lips that speak, in shares
/// of the forehead's light. The least sound that can be speech, of full scale, and how far it is above the room's noise.
const LEAST_LIPS: f32 = 0.012;
const LEAST_SOUND: f32 = 0.004;
const ABOVE_NOISE: f32 = 2.5;
/// How well lips and sound must go together: 1 if they rise and fall as one, and low for one short twitch.
const LEAST_SYNC: f32 = 0.5;
/// The fewest compared pictures that tell anything.
const LEAST_SAMPLES: usize = 4;
/// The sound may be this many pictures ahead: the camera's picture takes its time.
const MOST_LAG: usize = 2;

/// One compared picture.
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    at_ms: u32,
    lips: f32,
    /// Below 0 without a microphone.
    sound: f32,
}
const _: () = assert!(core::mem::size_of::<Sample>() <= 12);

/// Whether somebody speaks, as far as their lips tell.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LipVerdict {
    /// How well lips and sound go together, 0 to 1. Without a microphone, how much the lips move.
    pub score: f32,
    pub is_talking: bool,
    /// Somebody spoke, whoever it was.
    pub had_speech: bool,
}

#[derive(Clone, Copy, Debug)]
struct Track {
    /// 0 for none.
    id: u16,
    face: FaceBox,
    seen_ms: u32,
    /// Where the patches are.
    place: FaceBox,
    /// The last patches there, and when they were taken.
    mouth: Patch,
    forehead: Patch,
    patched_ms: Option<u32>,
    samples: [Sample; HISTORY],
    /// How many were ever taken.
    taken: u32,
}
const _: () = assert!(core::mem::size_of::<Track>() <= 1536 && !core::mem::needs_drop::<Track>());

impl Track {
    const NONE: Self = Self {
        id: 0, face: NOWHERE, seen_ms: 0, place: NOWHERE, mouth: [0.; COLUMNS * ROWS], forehead: [0.; COLUMNS * ROWS], patched_ms: None,
        samples: [Sample { at_ms: 0, lips: 0., sound: 0. }; HISTORY], taken: 0,
    };

    fn is_alive(&self, now_ms: u32) -> bool {
        self.id != 0 && now_ms.wrapping_sub(self.seen_ms) <= LOST_MS
    }

    fn is_same(&self, face: &FaceBox) -> bool {
        let ([x, y], [u, v]) = (self.face.middle(), face.middle());
        let (width, height) = (self.face.width().max(face.width()), self.face.height().max(face.height()));
        let is_near = (x - u).abs() < SAME_MIDDLE * width && (y - v).abs() < SAME_MIDDLE * height;
        let (small, large) = (self.face.size().min(face.size()), self.face.size().max(face.size()));
        self.face.overlap(face) >= SAME_OVERLAP || is_near && small * 2.5 >= large
    }

    fn compare(&mut self, now_ms: u32, picture: &Luma, sound: f32, is_steady: bool) {
        let ([x, y], [u, v]) = (self.place.middle(), self.face.middle());
        let (width, height) = (self.place.width(), self.place.height());
        let stays = (x - u).abs() < STAYS * width && (y - v).abs() < STAYS * height && (self.face.width() - width).abs() < STAYS_SIZE * width;
        if !stays {
            (self.place, self.patched_ms) = (self.face, None);
        }
        let (mut mouth, mut forehead) = (picture.patch(&self.place, MOUTH), picture.patch(&self.place, FOREHEAD));
        // The camera's exposure changes both alike, and the forehead tells by how much.
        let light = (forehead.iter().sum::<f32>() / forehead.len() as f32).max(DARK);
        mouth.iter_mut().chain(&mut forehead).for_each(|v| *v /= light);
        let is_next = self.patched_ms.is_some_and(|at| now_ms.wrapping_sub(at) <= APART_MS);
        if is_next && is_steady {
            let lips = (change(&mouth, &self.mouth) - REFERENCE * change(&forehead, &self.forehead)).max(0.);
            self.samples[self.taken as usize % HISTORY] = Sample { at_ms: now_ms, lips, sound };
            self.taken = self.taken.wrapping_add(1);
        }
        (self.mouth, self.forehead, self.patched_ms) = (mouth, forehead, Some(now_ms));
    }

    fn verdict(&self, now_ms: u32, window_ms: u32, noise: f32) -> LipVerdict {
        let (mut lips, mut sound, mut count) = ([0.; HISTORY], [0.; HISTORY], 0);
        let (mut has_sound, mut loudest) = (true, 0f32);
        // The oldest first.
        for i in (1..=self.taken.min(HISTORY as u32)).rev() {
            let sample = &self.samples[self.taken.wrapping_sub(i) as usize % HISTORY];
            if now_ms.wrapping_sub(sample.at_ms) > window_ms {
                continue;
            }
            has_sound &= sample.sound >= 0.;
            loudest = loudest.max(sample.sound);
            (lips[count], sound[count]) = (sample.lips, (sample.sound - noise).max(0.));
            count += 1;
        }
        let (lips, sound) = (&lips[..count], &sound[..count]);
        let had_speech = has_sound && loudest >= LEAST_SOUND.max(ABOVE_NOISE * noise);
        if count < LEAST_SAMPLES {
            return LipVerdict { had_speech: count > 0 && had_speech, ..LipVerdict::default() };
        }
        let moves = lips.iter().sum::<f32>() / count as f32;
        let together = if has_sound {
            (0..=MOST_LAG.min(count - LEAST_SAMPLES)).map(|lag| likeness(&lips[lag..], &sound[..count - lag])).fold(0., f32::max)
        } else {
            // Lips that go on moving, by the same measure.
            likeness(lips, &[1.; HISTORY][..count])
        };
        let is_talking = moves >= LEAST_LIPS && together >= LEAST_SYNC && (had_speech || !has_sound);
        let score = if has_sound && !had_speech { 0. } else { together * (moves / LEAST_LIPS).min(1.) };
        LipVerdict { score: score.clamp(0., 1.), is_talking, had_speech }
    }
}

const NOWHERE: FaceBox = FaceBox { x1: 0., y1: 0., x2: 0., y2: 0., score: 0. };

/// The mean difference of two patches.
fn change(a: &Patch, b: &Patch) -> f32 {
    a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum::<f32>() / a.len() as f32
}

/// The cosine of the angle between two rows of numbers, none below 0.
fn likeness(a: &[f32], b: &[f32]) -> f32 {
    let (mut ab, mut aa, mut bb) = (0., 0., 0.);
    for (a, b) in a.iter().zip(b) {
        (ab, aa, bb) = (ab + a * b, aa + a * a, bb + b * b);
    }
    if aa * bb > 0. { ab / sqrt_f32(aa * bb) } else { 0. }
}

/// A picture's light, with packed rows.
struct Luma<'a> {
    y: &'a [u8],
    width: usize,
    height: usize,
}

impl Luma<'_> {
    /// The mean light in each cell of a part of a face, out of a few pixels of each.
    fn patch(&self, face: &FaceBox, [left, top, right, bottom]: [f32; 4]) -> Patch {
        let (x, y) = (face.x1 * self.width as f32, face.y1 * self.height as f32);
        let (width, height) = (face.width() * self.width as f32, face.height() * self.height as f32);
        let columns: [usize; COLUMNS * PROBES] = probes(x + left * width, (right - left) * width, self.width);
        let rows: [usize; ROWS * PROBES] = probes(y + top * height, (bottom - top) * height, self.height);
        let mut out = [0u32; COLUMNS * ROWS];
        for (rows, out) in rows.chunks_exact(PROBES).zip(out.chunks_exact_mut(COLUMNS)) {
            for row in rows {
                let line = &self.y[row * self.width..][..self.width];
                for (columns, out) in columns.chunks_exact(PROBES).zip(&mut *out) {
                    *out += columns.iter().map(|x| u32::from(line[*x])).sum::<u32>();
                }
            }
        }
        out.map(|sum| sum as f32 / (PROBES * PROBES) as f32)
    }
}

/// Evenly spread pixels of a side, within it.
fn probes<const N: usize>(start: f32, len: f32, side: usize) -> [usize; N] {
    // A number below 0, or none, becomes 0.
    core::array::from_fn(|i| ((start + (i as f32 + 0.5) * len / N as f32) as usize).min(side - 1))
}

/// A face in the newest picture.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Seen {
    /// The same in every picture that shows this face. Never 0.
    pub id: u16,
    pub face: FaceBox,
    /// About the last [`VERDICT_MS`].
    pub verdict: LipVerdict,
}

/// What one picture showed, and what was heard until then.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Observation {
    /// When the picture was taken.
    pub at_ms: u32,
    /// The picture's width by its height.
    pub aspect: f32,
    /// Somebody speaks now, whoever it is.
    pub hears_speech: bool,
    count: u8,
    faces: [Seen; MAX_TRACKS],
}
const _: () = assert!(core::mem::size_of::<Observation>() <= 144 && !core::mem::needs_drop::<Observation>());

impl Observation {
    /// Without the faces past the first [`MAX_TRACKS`].
    pub fn new(at_ms: u32, aspect: f32, hears_speech: bool, faces: impl IntoIterator<Item = Seen>) -> Self {
        let mut out = Self { at_ms, aspect, hears_speech, ..Self::default() };
        for (to, face) in out.faces.iter_mut().zip(faces) {
            *to = face;
            out.count += 1;
        }
        out
    }

    pub fn faces(&self) -> &[Seen] {
        &self.faces[..usize::from(self.count)]
    }
}

pub struct LipSyncTracker {
    tracks: [Track; MAX_TRACKS],
    last_id: u16,
    now_ms: u32,
    /// The room's own noise: it follows a quieter sound at once, and a louder one slowly.
    noise: Option<f32>,
}

impl Default for LipSyncTracker {
    fn default() -> Self {
        Self { tracks: [Track::NONE; MAX_TRACKS], last_id: 0, now_ms: 0, noise: None }
    }
}

impl LipSyncTracker {
    /// Takes the next picture's light `y`, with packed rows, and the faces found in it. `mic_rms` is the sound since the
    /// last picture, 1 for full scale, `None` without a microphone. `camera_rad_s` is how fast the camera turns.
    ///
    /// A picture that is not as long as it says shows nobody.
    pub fn update(&mut self, now_ms: u32, (y, width, height): (&[u8], usize, usize), faces: &[FaceBox], mic_rms: Option<f32>, camera_rad_s: f32) -> Observation {
        self.now_ms = now_ms;
        let sound = mic_rms.filter(|rms| rms.is_finite()).map(|rms| rms.max(0.));
        if let Some(sound) = sound {
            let noise = self.noise.unwrap_or(sound);
            self.noise = Some(if sound < noise { sound } else { noise + (sound - noise) * 0.01 });
        }
        let noise = self.noise.unwrap_or(0.);
        let is_speech = |sound: f32| sound >= LEAST_SOUND.max(ABOVE_NOISE * noise);
        let aspect = if height == 0 { 1. } else { width as f32 / height as f32 };
        let hears_speech = sound.is_some_and(is_speech);
        if width == 0 || height == 0 || width.checked_mul(height) != Some(y.len()) {
            return Observation::new(now_ms, aspect, hears_speech, []);
        }
        let picture = Luma { y, width, height };
        let is_steady = camera_rad_s.abs() < BLURS_RAD_S;
        // A bit for each track that has its face in this picture.
        let mut taken = 0u8;
        for face in faces.iter().take(MAX_TRACKS) {
            let Some(i) = self.track_for(face, taken) else { continue };
            taken |= 1 << i;
            let track = &mut self.tracks[i];
            (track.face, track.seen_ms) = (*face, now_ms);
            track.compare(now_ms, &picture, sound.unwrap_or(-1.), is_steady);
        }
        let seen = self.tracks.iter().enumerate().filter(|(i, _)| taken >> i & 1 != 0);
        Observation::new(now_ms, aspect, hears_speech, seen.map(|(_, track)| Seen { id: track.id, face: track.face, verdict: track.verdict(now_ms, VERDICT_MS, noise) }))
    }

    /// The track of this face, or a fresh one in the place of a lost one.
    fn track_for(&mut self, face: &FaceBox, taken: u8) -> Option<usize> {
        let now_ms = self.now_ms;
        let open = |i: &usize| taken >> i & 1 == 0;
        let known = (0..MAX_TRACKS).filter(open).filter(|i| self.tracks[*i].is_alive(now_ms) && self.tracks[*i].is_same(face));
        if let Some(i) = known.max_by(|a, b| self.tracks[*a].face.overlap(face).total_cmp(&self.tracks[*b].face.overlap(face))) {
            return Some(i);
        }
        let age = |i: &usize| if self.tracks[*i].id == 0 { u32::MAX } else { now_ms.wrapping_sub(self.tracks[*i].seen_ms) };
        // The first of the oldest.
        let i = (0..MAX_TRACKS).filter(open).min_by_key(|i| u32::MAX - age(i))?;
        self.last_id = self.last_id.checked_add(1).unwrap_or(1);
        self.tracks[i] = Track { id: self.last_id, ..Track::NONE };
        Some(i)
    }

    /// Whether this face spoke in the last `window_ms`. Nothing is known of one that is not followed.
    pub fn evaluate_speaker(&self, track_id: u16, window_ms: u32) -> LipVerdict {
        let track = self.tracks.iter().find(|track| track.id == track_id && track.is_alive(self.now_ms));
        track.map_or(LipVerdict::default(), |track| track.verdict(self.now_ms, window_ms, self.noise.unwrap_or(0.)))
    }
}
