//! Whom the head looks at, and how it turns there.
//!
//! Angles are the head's own against its body, from the standing pose, in rad: yaw grows to the robot's left, pitch
//! downwards. Each face is remembered by its bearing, the angles at which the head would look straight at it. They are
//! worked out from where the head was when the picture was taken, so a slow finder makes the head late but never makes
//! it swing.
//!
//! Called by its name, the robot stays with whoever it looks at if their lips moved with the sound. If they kept still it
//! looks for somebody else, and leaves out the place of the first for [`ReflexConfig::dismiss_ms`].

use crate::lip_sync::{Observation, Seen};
use crate::math::angle_of;

/// The most that the head turns from the standing pose either way: yaw, pitch. Within what the controller allows.
pub const MOST_TURN: [f32; 2] = [0.8, 0.4];
/// The neck's pitch, and the head's pitch, yaw and roll: as the controller takes them.
pub type HeadCommand = [f32; 4];

// ---- The motion ----

/// Turns the head to an angle without overshooting it, critically damped.
#[derive(Clone, Copy, Debug, Default)]
pub struct HeadGazeController {
    /// Yaw, pitch.
    at: [f32; 2],
    speed: [f32; 2],
}

impl HeadGazeController {
    /// How fast it closes in, 1/s: most of the way takes three times its inverse.
    const STIFFNESS: f32 = 6.;
    /// The most that the speed changes, rad/s2. Well above what the stiffness asks for on short ways.
    const MOST_PUSH: f32 = 12.;

    /// From where the head is, at rest.
    pub fn starting_at(at: [f32; 2]) -> Self {
        Self { at: clamped(at), speed: [0.; 2] }
    }

    pub fn at(&self) -> [f32; 2] {
        self.at
    }

    /// One step of `dt` seconds towards `to`, no faster than `most_rad_s`.
    pub fn step(&mut self, to: [f32; 2], most_rad_s: f32, dt: f32) -> [f32; 2] {
        let to = clamped(to);
        // A step that came late must not become a jump.
        let dt = if dt > 0. { dt.min(0.05) } else { 0. };
        for ((at, speed), to) in self.at.iter_mut().zip(&mut self.speed).zip(to) {
            let way = to - *at;
            // The spring's pull as a speed, so that a long way is travelled at the limit and ends softly.
            let wanted = (way * Self::STIFFNESS / 2.).clamp(-most_rad_s, most_rad_s);
            let push = (2. * Self::STIFFNESS * (wanted - *speed)).clamp(-Self::MOST_PUSH, Self::MOST_PUSH);
            *speed += push * dt;
            *at += *speed * dt;
        }
        self.at = clamped(self.at);
        self.at
    }
}

/// Within the limits. What is no number becomes 0.
fn clamped(at: [f32; 2]) -> [f32; 2] {
    core::array::from_fn(|i| if at[i].is_finite() { at[i].clamp(-MOST_TURN[i], MOST_TURN[i]) } else { 0. })
}

// ---- The decision ----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    /// Nobody is there, or the head is somebody else's to move.
    #[default]
    Idle,
    Tracking,
    /// The robot was called, and is about to tell by whom.
    WakeVerify,
    Scanning,
}

#[derive(Clone, Copy, Debug)]
pub struct ReflexConfig {
    /// ESTIMATE. Half the camera's vertical field of view, as a slope: 52 degrees in all.
    pub half_view: f32,
    /// Where a face should be in the picture: a little above the middle, as if looked in the eye.
    pub aim: [f32; 2],
    /// How far from there a face may be before the head follows, in shares of the picture.
    pub deadband: f32,
    pub track_rad_s: f32,
    pub scan_rad_s: f32,
    /// How far a scan turns either way, and at which pitch: faces are higher than the robot.
    pub scan_yaw: f32,
    pub scan_pitch: f32,
    /// How far back somebody may have spoken to be the one who called. The name is recognised elsewhere, and that
    /// takes its time.
    pub wake_memory_ms: u32,
    /// For how long, and how far either way, the place of somebody who kept still is left out.
    pub dismiss_ms: u32,
    pub dismiss_yaw: f32,
    /// A short lift of the head for whoever called.
    pub perk_ms: u32,
    pub perk_pitch: f32,
    /// How long the head is left alone after somebody has moved it, or the robot, themselves.
    pub manual_ms: u32,
    /// Loud speech alone counts as a call, without the robot's name.
    pub wakes_on_speech: bool,
}

impl Default for ReflexConfig {
    fn default() -> Self {
        Self {
            half_view: 0.488,
            aim: [0.5, 0.42],
            deadband: 0.05,
            track_rad_s: 1.2,
            scan_rad_s: 0.7,
            scan_yaw: 0.75,
            scan_pitch: -0.08,
            wake_memory_ms: 2000,
            dismiss_ms: 4000,
            dismiss_yaw: 0.3,
            perk_ms: 600,
            perk_pitch: -0.08,
            manual_ms: 3000,
            wakes_on_speech: false,
        }
    }
}

/// What the reflex does, for whoever watches the robot.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ReflexStatus {
    pub phase: Phase,
    /// The one that the head looks at, if they were in the last picture.
    pub face: Option<Seen>,
    /// They spoke when the robot was called, or speak now.
    pub lip_talking: bool,
    pub hears_speech: bool,
    /// Faces in the last picture.
    pub faces: u8,
    /// Yaw, pitch: where the reflex turns the head, 0 while it leaves it alone.
    pub head_rad: [f32; 2],
}

/// Without a picture for so long there are no eyes, and the reflex does nothing.
const BLIND_MS: u32 = 1000;
/// A face that is away for so long is gone, and nobody is tracked.
const GONE_MS: u32 = 1000;
/// A face in a picture no older than this is in sight.
const IN_SIGHT_MS: u32 = 400;
/// For speech without the name: how long lips are watched before it is told whose they were.
const LISTEN_MS: u32 = 600;
/// Two bearings that are as near as this are of the same face, whatever its number.
const SAME_YAW: f32 = 0.35;
/// The head is there.
const THERE: f32 = 0.05;
const REMEMBERED: usize = 6;
const DISMISSED: usize = 4;
/// Steps that the head's way is remembered for: 0.64 s at 50 Hz, longer than a picture takes until it is understood.
const WAY: usize = 32;

/// A face that was seen, by where the head must turn to look at it.
#[derive(Clone, Copy, Debug, Default)]
struct Known {
    /// 0 for none.
    id: u16,
    bearing: [f32; 2],
    seen_ms: u32,
    talked_ms: Option<u32>,
    seen: Seen,
}

#[derive(Clone, Copy, Debug)]
struct Sector {
    id: u16,
    yaw: f32,
    until_ms: u32,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Idle,
    Tracking { id: u16, seen_ms: u32 },
    WakeVerify { due_ms: u32, id: u16 },
    /// On the way to the first of the turns that are left. `from` was looked at before.
    Scanning { leg: u8, side: f32, from: Option<[f32; 2]> },
}

/// Whether `now_ms` is at or past `then_ms`. Both wrap.
fn is_past(now_ms: u32, then_ms: u32) -> bool {
    now_ms.wrapping_sub(then_ms) <= u32::MAX / 2
}

pub struct ActiveSpeakerReflex {
    config: ReflexConfig,
    state: State,
    now_ms: u32,
    /// The head, while the reflex moves it.
    gaze: Option<HeadGazeController>,
    target: [f32; 2],
    /// Until then the head is somebody else's.
    manual_until_ms: Option<u32>,
    perk_until_ms: Option<u32>,
    /// The one who called, as long as they are tracked.
    caller: u16,
    known: [Known; REMEMBERED],
    dismissed: [Option<Sector>; DISMISSED],
    /// Where the head was, yaw and pitch, at each of the last steps.
    way: [(u32, [f32; 2]); WAY],
    steps: u32,
    /// The time of the newest picture.
    picture_ms: Option<u32>,
    hears_speech: bool,
    faces: u8,
}
const _: () = assert!(core::mem::size_of::<ActiveSpeakerReflex>() <= 1200 && !core::mem::needs_drop::<ActiveSpeakerReflex>());

impl ActiveSpeakerReflex {
    pub fn new(config: ReflexConfig) -> Self {
        Self {
            config, state: State::Idle, now_ms: 0, gaze: None, target: [0.; 2], manual_until_ms: None, perk_until_ms: None, caller: 0,
            known: [Known::default(); REMEMBERED], dismissed: [None; DISMISSED], way: [(0, [0.; 2]); WAY], steps: 0, picture_ms: None, hears_speech: false, faces: 0,
        }
    }

    /// There were pictures within the last second. Without, a call leads nowhere.
    pub fn can_see(&self, now_ms: u32) -> bool {
        self.picture_ms.is_some_and(|at| now_ms.wrapping_sub(at) <= BLIND_MS)
    }

    /// The robot's name was heard. Whoever has just moved the head keeps it for their time, and only then it turns.
    pub fn on_wake_word(&mut self, now_ms: u32) {
        self.state = State::WakeVerify { due_ms: now_ms, id: self.looked_at() };
    }

    /// Somebody moves the head or the robot themselves: the reflex leaves the head as it is for a while.
    pub fn yield_to_manual(&mut self, now_ms: u32) {
        self.let_go();
        self.manual_until_ms = Some(now_ms.wrapping_add(self.config.manual_ms));
    }

    /// Forgets what it was about, and moves nothing until it sees or hears something new.
    pub fn let_go(&mut self) {
        (self.state, self.gaze, self.perk_until_ms, self.caller) = (State::Idle, None, None, 0);
        self.dismissed = [None; DISMISSED];
    }

    fn looked_at(&self) -> u16 {
        match self.state {
            State::Tracking { id, .. } | State::WakeVerify { id, .. } => id,
            State::Idle | State::Scanning { .. } => 0,
        }
    }

    /// What the newest picture showed. It may have been taken a while ago.
    pub fn observe(&mut self, seen: &Observation) {
        // Speech begins: whose it is shows in a moment.
        let begins = seen.hears_speech && !self.hears_speech;
        (self.picture_ms, self.hears_speech, self.faces) = (Some(seen.at_ms), seen.hears_speech, seen.faces().len() as u8);
        let head = self.head_at(seen.at_ms);
        for face in seen.faces() {
            let [x, y] = face.face.middle();
            let [aim_x, aim_y] = self.config.aim;
            let slope = 2. * self.config.half_view;
            let bearing = clamped([head[0] + angle_of((aim_x - x) * slope * seen.aspect), head[1] + angle_of((y - aim_y) * slope)]);
            let place = self.known.iter().position(|known| known.id == face.id);
            let age = |known: &Known| if known.id == 0 { u32::MAX } else { seen.at_ms.wrapping_sub(known.seen_ms) };
            let oldest = || (0..REMEMBERED).max_by_key(|i| age(&self.known[*i])).unwrap_or(0);
            let known = &mut self.known[place.unwrap_or_else(oldest)];
            let talked_ms = if face.verdict.is_talking { Some(seen.at_ms) } else { known.talked_ms.filter(|_| known.id == face.id) };
            *known = Known { id: face.id, bearing, seen_ms: seen.at_ms, talked_ms, seen: *face };
        }
        if let State::Tracking { id, seen_ms } = &mut self.state {
            if let Some(known) = self.known.iter().find(|known| known.id == *id && known.seen_ms == seen.at_ms) {
                *seen_ms = seen.at_ms;
                // The box trembles, and a servo that follows that buzzes.
                let [x, y] = known.seen.face.middle();
                if (x - self.config.aim[0]).abs() > self.config.deadband || (y - self.config.aim[1]).abs() > self.config.deadband {
                    self.target = known.bearing;
                }
            }
        }
        if begins && self.config.wakes_on_speech && matches!(self.state, State::Idle | State::Tracking { .. }) {
            self.state = State::WakeVerify { due_ms: self.now_ms.wrapping_add(LISTEN_MS), id: self.looked_at() };
        }
    }

    /// The head's angles when a picture was taken.
    fn head_at(&self, at_ms: u32) -> [f32; 2] {
        let steps = self.way.iter().take(self.steps.min(WAY as u32) as usize);
        steps.min_by_key(|(then, _)| at_ms.wrapping_sub(*then).min(then.wrapping_sub(at_ms))).map_or([0.; 2], |(_, head)| *head)
    }

    fn is_dismissed(&self, known: &Known) -> bool {
        let covers = |sector: &Sector| !is_past(self.now_ms, sector.until_ms) && (sector.id == known.id || (sector.yaw - known.bearing[0]).abs() <= self.config.dismiss_yaw);
        self.dismissed.iter().flatten().any(covers)
    }

    fn has_talked(&self, known: &Known) -> bool {
        known.talked_ms.is_some_and(|at| self.now_ms.wrapping_sub(at) <= self.config.wake_memory_ms)
    }

    /// The face in sight that is worth the most: one that has talked first, then the nearest. Dismissed ones only if they
    /// have talked.
    fn best_in_sight(&self) -> Option<Known> {
        let worth = |known: &Known| known.seen.face.size() + if self.has_talked(known) { 1. } else { 0. };
        let in_sight = self.known.iter().filter(|known| known.id != 0 && self.now_ms.wrapping_sub(known.seen_ms) <= IN_SIGHT_MS);
        in_sight.filter(|known| self.has_talked(known) || !self.is_dismissed(known)).max_by(|a, b| worth(a).total_cmp(&worth(b))).copied()
    }

    fn known(&self, id: u16) -> Option<Known> {
        self.known.iter().find(|known| id != 0 && known.id == id && self.now_ms.wrapping_sub(known.seen_ms) <= GONE_MS).copied()
    }

    fn track(&mut self, known: &Known) {
        (self.state, self.target) = (State::Tracking { id: known.id, seen_ms: self.now_ms }, known.bearing);
    }

    /// One step, 50 times a second. `head` is where the head is, yaw and pitch. Returns where it should go, or `None`
    /// to leave it as it is.
    pub fn step(&mut self, now_ms: u32, head: [f32; 2]) -> Option<HeadCommand> {
        let dt = if self.steps == 0 { 0. } else { now_ms.wrapping_sub(self.now_ms).min(1000) as f32 / 1000. };
        self.now_ms = now_ms;
        self.way[self.steps as usize % WAY] = (now_ms, clamped(head));
        // Once all places are in use only the remainder counts.
        self.steps = if self.steps == u32::MAX { WAY as u32 } else { self.steps + 1 };
        if self.manual_until_ms.is_some_and(|until| !is_past(now_ms, until)) {
            // Who called is told at once: later nobody knows any more who spoke.
            if let State::WakeVerify { due_ms, id } = self.state {
                if is_past(now_ms, due_ms) && self.can_see(now_ms) {
                    self.verify(id);
                }
            }
            return None;
        }
        self.manual_until_ms = None;
        if !self.can_see(now_ms) {
            if self.gaze.is_some() || !matches!(self.state, State::Idle) {
                self.let_go();
            }
            return None;
        }
        self.decide();
        let is_resting = matches!(self.state, State::Idle | State::WakeVerify { .. });
        if is_resting && self.gaze.is_none() {
            return None;
        }
        let gaze = self.gaze.get_or_insert(HeadGazeController::starting_at(head));
        let most = if matches!(self.state, State::Scanning { .. }) { self.config.scan_rad_s } else { self.config.track_rad_s };
        let mut target = self.target;
        if self.perk_until_ms.is_some_and(|until| !is_past(now_ms, until)) {
            target[1] += self.config.perk_pitch;
        } else {
            self.perk_until_ms = None;
        }
        let [yaw, pitch] = gaze.step(target, most, dt);
        // Back in the middle the head is free again.
        if matches!(self.state, State::Idle) && yaw.abs() < 0.005 && pitch.abs() < 0.005 {
            self.gaze = None;
            return Some([0.; 4]);
        }
        Some([0., pitch, yaw, 0.])
    }

    fn decide(&mut self) {
        match self.state {
            State::Idle => match self.best_in_sight() {
                Some(known) => self.track(&known),
                None => self.target = [0.; 2],
            },
            State::Tracking { id, seen_ms } => {
                let is_away = self.now_ms.wrapping_sub(seen_ms);
                if is_away > IN_SIGHT_MS {
                    // The same one under another number, or somebody who took their place.
                    if let Some(known) = self.best_in_sight().filter(|known| known.id != id && (known.bearing[0] - self.target[0]).abs() <= SAME_YAW) {
                        return self.track(&known);
                    }
                }
                if is_away > GONE_MS {
                    (self.state, self.caller) = (State::Idle, 0);
                }
            }
            State::WakeVerify { due_ms, id } => if is_past(self.now_ms, due_ms) { self.verify(id) },
            State::Scanning { .. } => self.scan(),
        }
    }

    /// Was it the one that the head looks at who called?
    fn verify(&mut self, id: u16) {
        let looked_at = self.known(id).or_else(|| self.best_in_sight());
        if let Some(known) = looked_at.filter(|known| self.has_talked(known)) {
            self.track(&known);
            self.caller = known.id;
            self.perk_until_ms = Some(self.now_ms.wrapping_add(self.config.perk_ms));
            return;
        }
        if let Some(known) = looked_at {
            self.dismiss(&known);
        }
        let yaw = self.gaze.map_or_else(|| self.head_at(self.now_ms), |gaze| gaze.at())[0];
        // The nearer end first.
        let side = if yaw < 0. { -1. } else { 1. };
        self.state = State::Scanning { leg: 0, side, from: looked_at.map(|known| known.bearing) };
        self.caller = 0;
        // Somebody else may be in the picture already.
        self.scan();
    }

    fn dismiss(&mut self, known: &Known) {
        // From when the head may turn.
        let from_ms = self.manual_until_ms.unwrap_or(self.now_ms);
        let sector = Sector { id: known.id, yaw: known.bearing[0], until_ms: from_ms.wrapping_add(self.config.dismiss_ms) };
        let now_ms = self.now_ms;
        let is_open = |place: &Option<Sector>| place.is_none_or(|old| old.id == known.id || is_past(now_ms, old.until_ms));
        // Without an open place the one that ends first makes room.
        let ends_first = |i: &usize| self.dismissed[*i].map_or(0, |old| old.until_ms.wrapping_sub(now_ms));
        let place = self.dismissed.iter().position(is_open).or_else(|| (0..DISMISSED).min_by_key(ends_first));
        self.dismissed[place.unwrap_or(0)] = Some(sector);
    }

    /// To one end, to the other, and back to where it was.
    fn scan(&mut self) {
        let State::Scanning { mut leg, side, from } = self.state else { return };
        if let Some(known) = self.best_in_sight() {
            if self.has_talked(&known) {
                self.caller = known.id;
            }
            return self.track(&known);
        }
        let end = |leg: u8| match leg {
            0 => [side * self.config.scan_yaw, self.config.scan_pitch],
            1 => [-side * self.config.scan_yaw, self.config.scan_pitch],
            _ => from.unwrap_or([0.; 2]),
        };
        if self.gaze.is_some_and(|gaze| (gaze.at()[0] - end(leg)[0]).abs() < THERE) {
            leg += 1;
        }
        self.target = end(leg);
        self.state = State::Scanning { leg, side, from };
        if leg > 2 {
            // Nobody else is there. Whoever was looked at before may be again.
            (self.state, self.dismissed) = (State::Idle, [None; DISMISSED]);
        }
    }

    pub fn status(&self) -> ReflexStatus {
        let phase = match self.state {
            State::Idle => Phase::Idle,
            State::Tracking { .. } => Phase::Tracking,
            State::WakeVerify { .. } => Phase::WakeVerify,
            State::Scanning { .. } => Phase::Scanning,
        };
        let id = self.looked_at();
        let can_see = self.can_see(self.now_ms);
        let face = self.known(id).filter(|known| can_see && Some(known.seen_ms) == self.picture_ms).map(|known| known.seen);
        ReflexStatus {
            phase,
            face,
            lip_talking: (id != 0 && id == self.caller) || face.is_some_and(|face| face.verdict.is_talking),
            hears_speech: can_see && self.hears_speech,
            faces: if can_see { self.faces } else { 0 },
            head_rad: self.gaze.map_or([0.; 2], |gaze| gaze.at()),
        }
    }
}
