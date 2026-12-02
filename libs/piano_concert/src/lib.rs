//! Concert Grand II. Construct the instrument off the audio thread, then
//! supply sample-offset events and planar output buffers to the callback.
mod hammer;
mod plate;
mod resonance;
mod room;
pub mod scale;
mod simd;
mod unison;
mod voice;
use plate::Plate;
use resonance::Resonance;
use room::Room;
use scale::{KeyScale, FIRST_KEY, LAST_KEY};
use voice::Voice;

pub const BLOCK: usize = 32;
pub const PRESET_NAME: &str = "Concert Grand II";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PianoEvent {
    NoteOn {
        key: u8,
        velocity: u8,
    },
    NoteOff {
        key: u8,
    },
    /// Continuous pedal travel, from fully damped (0) to fully lifted (1).
    Sustain {
        value: f32,
    },
    SoftPedal {
        on: bool,
    },
    Sostenuto {
        on: bool,
    },
    AllSoundOff,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedEvent {
    /// Sample position relative to the start of this callback.
    pub offset: u32,
    pub event: PianoEvent,
}

#[derive(Clone, Copy, Debug)]
pub struct ConcertConfig {
    /// Level difference in dB between velocities 1 and 127.
    pub dynamics_db: f64,
    /// Relative slope at maximum velocity on the normalized decibel curve.
    /// Unity is the concert action. Smaller values raise middle velocities
    /// while preserving the endpoints and hammer timbre.
    pub touch_slope: f64,
    /// Multiplier on nonlinear felt stiffness.
    pub hammer_hardness: f64,
    /// Treble tilt of the shank and felt percussion in dB.
    pub hammer_tone_db: f64,
    /// Linear level of the action and damper sounds.
    pub hammer_noise: f64,
    /// Spread between the outside strings, in cents.
    pub unison_cents: f64,
    /// Level of duplex strings, undamped strings and cabinet resonances.
    pub halo: f64,
    /// Return from the open string bed under the sustain pedal.
    pub sympathetic: f64,
    /// Quadratic bridge-to-longitudinal coupling strength.
    pub phantoms: f64,
    /// Lid opening from closed (0) to full stick (1).
    pub lid_open: f64,
    /// Multiplier on stereo microphone spacing.
    pub stereo_width: f64,
    /// Early and late reflection level, from dry (0) to full (1).
    pub room_mix: f32,
}
impl Default for ConcertConfig {
    fn default() -> Self {
        Self {
            dynamics_db: 38.,
            touch_slope: 1.0,
            hammer_hardness: 1.,
            hammer_tone_db: 0.,
            hammer_noise: 1.,
            unison_cents: 0.85,
            halo: 1.,
            sympathetic: 1.,
            phantoms: 1.,
            lid_open: 1.,
            stereo_width: 1.,
            room_mix: 0.72,
        }
    }
}

// Events arriving during a stop have no intervening synthesis samples. Their
// keyboard state can therefore be folded in order without an unbounded queue.
#[derive(Clone, Copy, Default)]
struct PendingKey {
    velocity: u8,
    soft: bool,
    caught: bool,
    down: bool,
}
#[derive(Default, Clone, Copy)]
struct Pedals {
    lift: f32,
    soft: bool,
    sostenuto: bool,
}

pub struct ConcertPiano {
    rate: f32,
    config: ConcertConfig,
    master_gain: f32,
    scale: [KeyScale; 88],
    voices: Vec<Voice>,
    plate: Plate,
    resonance: Resonance,
    room: Room,
    pedals: Pedals,
    clock: usize,
    fade: usize,
    window: Vec<f32>,
    pending: [PendingKey; 88],
    next_pedals: Pedals,
    sounding: bool,
}
impl ConcertPiano {
    pub fn new(sample_rate: f32) -> Self {
        Self::with_config(sample_rate, &ConcertConfig::default())
    }
    pub fn with_config(sample_rate: f32, config: &ConcertConfig) -> Self {
        assert!(
            sample_rate.is_finite() && sample_rate >= 8000.,
            "invalid audio sample rate"
        );
        let mut c = *config;
        for v in [
            c.dynamics_db,
            c.touch_slope,
            c.hammer_hardness,
            c.hammer_tone_db,
            c.hammer_noise,
            c.unison_cents,
            c.halo,
            c.sympathetic,
            c.phantoms,
            c.lid_open,
            c.stereo_width,
            c.room_mix as f64,
        ] {
            assert!(v.is_finite(), "non-finite concert configuration");
        }
        c.hammer_hardness = c.hammer_hardness.clamp(0.25, 4.);
        c.lid_open = c.lid_open.clamp(0., 1.);
        c.unison_cents = c.unison_cents.clamp(0., 8.);
        assert!(c.touch_slope > 0., "touch slope must be positive");
        c.dynamics_db = c.dynamics_db.clamp(0., 100.);
        c.hammer_tone_db = c.hammer_tone_db.clamp(-48., 24.);
        c.room_mix = c.room_mix.clamp(0., 1.);
        let rate = sample_rate as f64;
        let scale = scale::build_scale();
        let plate = Plate::new(&scale, rate, &c);
        let resonance = Resonance::new(&scale, &plate, rate, &c);
        let voices = scale
            .iter()
            .map(|k| Voice::new(k, &plate, &resonance, rate, &c))
            .collect();
        let len = (rate * 0.008).round() as usize;
        let window = (0..len)
            .map(|i| (0.5 + 0.5 * (std::f64::consts::PI * (i + 1) as f64 / len as f64).cos()) as f32)
            .collect();
        Self {
            rate: sample_rate,
            config: c,
            master_gain: 1.0,
            scale,
            voices,
            plate,
            resonance,
            room: Room::new(rate, c.room_mix),
            pedals: Pedals::default(),
            clock: 0,
            fade: 0,
            window,
            pending: [PendingKey::default(); 88],
            next_pedals: Pedals::default(),
            sounding: false,
        }
    }
    pub fn sample_rate(&self) -> f32 {
        self.rate
    }
    /// Linear output gain (0 to 8), applied after the instrument and its room.
    pub fn set_master_gain(&mut self, gain: f32) {
        self.master_gain = if gain.is_finite() { gain.clamp(0.0, 8.0) } else { 1.0 };
    }
    pub fn scale(&self) -> &[KeyScale; 88] {
        &self.scale
    }
    pub fn reset(&mut self) {
        for v in &mut self.voices {
            v.clear();
        }
        self.plate.clear();
        self.resonance.clear();
        self.room.clear();
        self.pedals = Pedals::default();
        self.sounding = false;
        self.clock = 0;
        self.fade = 0;
        self.pending.fill(PendingKey::default());
        self.next_pedals = Pedals::default();
    }
    fn strike(&mut self, key: u8, velocity: u8, soft: bool) {
        let v = &mut self.voices[(key - FIRST_KEY) as usize];
        v.pedal(self.pedals.lift);
        let energy = v.strike(velocity, soft, &self.config);
        let contact_velocity = if soft { velocity.saturating_sub(12) } else { velocity };
        let contact = hammer::contact_velocity(&self.scale[(key - FIRST_KEY) as usize], contact_velocity.min(127));
        self.resonance.strike(key, energy * v.halo_rms, contact as f32);
        self.plate
            .impact(key, 0.020 * energy * self.config.hammer_noise as f32);
        self.sounding = true;
    }
    fn defer(&mut self, e: PianoEvent) {
        use PianoEvent::*;
        match e {
            NoteOn { key, velocity } => {
                let k = &mut self.pending[(key - FIRST_KEY) as usize];
                k.down = true;
                k.soft = self.next_pedals.soft;
                k.velocity = velocity;
            }
            NoteOff { key } => self.pending[(key - FIRST_KEY) as usize].down = false,
            Sustain { value } => self.next_pedals.lift = value,
            SoftPedal { on } => self.next_pedals.soft = on,
            Sostenuto { on } => {
                if on != self.next_pedals.sostenuto {
                    for k in &mut self.pending {
                        k.caught = on && k.down;
                    }
                }
                self.next_pedals.sostenuto = on;
            }
            AllSoundOff => self.pending.fill(PendingKey::default()),
        }
    }
    pub fn apply_event(&mut self, event: PianoEvent) {
        use PianoEvent::*;
        let event = match event {
            NoteOn { key, .. } | NoteOff { key } if !(FIRST_KEY..=LAST_KEY).contains(&key) => return,
            NoteOn { key, velocity: 0 } => NoteOff { key },
            Sustain { value } => Sustain {
                value: if value.is_finite() {
                    value.clamp(0., 1.)
                } else {
                    0.
                },
            },
            e => e,
        };
        if self.fade > 0 {
            return self.defer(event);
        }
        match event {
            NoteOn { key, velocity } => self.strike(key, velocity, self.pedals.soft),
            NoteOff { key } => {
                let v = &mut self.voices[(key - FIRST_KEY) as usize];
                if v.down && key <= scale::LAST_DAMPER && self.pedals.lift < 1. {
                    self.resonance.release();
                }
                v.down = false;
                v.damper(self.pedals.lift);
            }
            Sustain { value } => {
                self.sounding |= value < self.pedals.lift && self.config.hammer_noise > 0.;
                self.pedals.lift = value;
                self.resonance.pedal(value);
                for v in &mut self.voices {
                    v.pedal(value);
                    v.damper(value);
                }
            }
            SoftPedal { on } => self.pedals.soft = on,
            Sostenuto { on } => {
                if self.pedals.sostenuto != on {
                    for v in &mut self.voices {
                        v.caught = v.down && on;
                        v.damper(self.pedals.lift);
                    }
                }
                self.pedals.sostenuto = on;
            }
            AllSoundOff => {
                if self.sounding {
                    self.fade = self.window.len();
                    self.next_pedals = self.pedals;
                    self.pending.fill(PendingKey::default());
                }
            }
        }
    }
    fn finish_fade(&mut self) {
        let pending = self.pending;
        let clock = self.clock;
        let pedals = self.next_pedals;
        self.reset();
        self.clock = clock;
        self.pedals = pedals;
        self.resonance.pedal(pedals.lift);
        for (i, k) in pending.iter().enumerate() {
            if k.velocity > 0 {
                self.strike(FIRST_KEY + i as u8, k.velocity, k.soft);
                let v = &mut self.voices[i];
                v.down = k.down;
                v.caught = k.caught;
                v.damper(pedals.lift);
            }
        }
    }
    /// Events are in ascending offset order. An event at the end of the
    /// output takes effect before the next sample. Both outputs are replaced.
    pub fn process(&mut self, events: &[TimedEvent], l: &mut [f32], r: &mut [f32]) {
        assert_eq!(l.len(), r.len());
        l.fill(0.);
        r.fill(0.);
        let (mut pos, mut ei) = (0, 0);
        loop {
            while ei < events.len() && events[ei].offset as usize <= pos {
                self.apply_event(events[ei].event);
                ei += 1;
            }
            if pos == l.len() {
                break;
            }
            let end = events
                .get(ei)
                .map_or(l.len(), |e| (e.offset as usize).min(l.len()));
            let mut n = (end - pos).min(BLOCK - self.clock % BLOCK);
            if self.fade > 0 {
                n = n.min(self.fade);
            }
            if self.sounding {
                if self.clock % BLOCK == 0 {
                    let flush = self.clock % 1024 == 0;
                    for v in &mut self.voices {
                        if v.active {
                            v.control(flush);
                        }
                    }
                    if flush {
                        self.resonance.flush();
                        self.plate.flush();
                    }
                }
                for v in &self.voices {
                    if v.active && v.onset_left() > 0 {
                        n = n.min(v.onset_left());
                    }
                }
                let (left, right) = (&mut l[pos..pos + n], &mut r[pos..pos + n]);
                let (mut bridge, mut action) = ([0.; BLOCK], [0.; BLOCK]);
                for v in &mut self.voices {
                    if v.active {
                        v.render(left, right, &mut bridge, &mut action);
                    }
                }
                self.plate.render(&bridge[..n], &action[..n], left, right);
                self.resonance.render(&bridge[..n], &action[..n], left, right);
                self.room.render(left, right);
                if self.fade > 0 {
                    let start = self.window.len() - self.fade;
                    for j in 0..n {
                        left[j] *= self.window[start + j];
                        right[j] *= self.window[start + j];
                    }
                    self.fade -= n;
                    if self.fade == 0 {
                        self.finish_fade();
                    }
                }
            }
            pos += n;
            self.clock = self.clock.wrapping_add(n);
        }
        if self.master_gain != 1.0 {
            for sample in l.iter_mut().chain(r.iter_mut()) {
                *sample *= self.master_gain;
            }
        }
    }
}
#[cfg(test)]
extern crate self as makepad_piano_concert;
#[cfg(test)]
mod tests;
