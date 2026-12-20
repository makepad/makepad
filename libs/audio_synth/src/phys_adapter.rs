//! The physical-modeling instrument family (`makepad-phys-instruments`) on the
//! shared [`Instrument`] interface: the convergent grand piano, the Willow
//! Flute (*Pajupilli*), woodwinds, brass, plucked and bowed strings and
//! mallets.
//!
//! The family is inspired by **Jyrki Alakuijala**'s `pajupilli`
//! simulated-instrument work; the models are original clean-room
//! `MIT OR Apache-2.0` Rust.

use crate::instrument::{Control, Instrument};
use makepad_phys_instruments::{PhysControl, PhysInstrument, PhysicalKind};

pub struct PhysInstrumentAdapter {
    inner: Box<dyn PhysInstrument>,
}

impl PhysInstrumentAdapter {
    /// Builds the reference instrument and allocates all its state: never on the audio thread.
    pub fn new(kind: PhysicalKind, rate: f32) -> Self {
        Self::with_variation(kind, rate, 0)
    }

    /// Builds one individual instrument: each non-zero `variation` is its own instrument and
    /// player (body, bore or bar, breath, bow, touch), the same every time; `0` is the
    /// reference instrument. Allocates: never on the audio thread.
    pub fn with_variation(kind: PhysicalKind, rate: f32, variation: u64) -> Self {
        PhysInstrumentAdapter { inner: kind.build_with_variation(rate, variation) }
    }
}

/// The physical control a shared control drives; both use the same units
/// (pedals and levels 0..1, pitch bend in semitones).
fn phys_control(control: Control) -> PhysControl {
    match control {
        Control::Sustain => PhysControl::Sustain,
        Control::Soft => PhysControl::Soft,
        Control::Sostenuto => PhysControl::Sostenuto,
        Control::Volume => PhysControl::Volume,
        Control::Modulation => PhysControl::Modulation,
        Control::PitchBend => PhysControl::PitchBend,
        Control::Brightness => PhysControl::Brightness,
        Control::Breath => PhysControl::Breath,
        Control::Stopped => PhysControl::Stopped,
    }
}

impl Instrument for PhysInstrumentAdapter {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn sample_rate(&self) -> f32 {
        self.inner.sample_rate()
    }

    fn note_on(&mut self, note: u8, velocity: u8) {
        self.inner.note_on(note.min(127), velocity.min(127));
    }

    fn note_off(&mut self, note: u8) {
        self.inner.note_off(note.min(127));
    }

    fn control(&mut self, control: Control, value: f32) {
        self.inner.control(phys_control(control), value);
    }

    fn all_notes_off(&mut self) {
        self.inner.all_notes_off();
    }

    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]) {
        self.inner.render(out_l, out_r);
    }

    fn is_active(&self) -> bool {
        self.inner.is_active()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruments::{build, build_with_variation, parse_kind};

    /// Energy per sample of the next `frames`, rendered in host-sized blocks.
    fn level(inst: &mut dyn Instrument, frames: usize) -> f32 {
        let (mut l, mut r) = ([0.0f32; 480], [0.0f32; 480]);
        let mut energy = 0.0f64;
        for _ in 0..frames / l.len() {
            inst.render(&mut l, &mut r);
            assert!(l.iter().chain(&r).all(|x| x.is_finite() && x.abs() <= 1.0), "{} left full scale", inst.name());
            energy += l.iter().chain(&r).map(|x| f64::from(x * x)).sum::<f64>();
        }
        (energy / (2 * frames) as f64).sqrt() as f32
    }

    #[test]
    fn every_physical_instrument_plays_in_stereo_and_dies_away_after_note_off() {
        let rate = 48_000.0;
        for &kind in PhysicalKind::ALL {
            let parsed = parse_kind(kind.canonical_name(), None).unwrap_or_else(|| panic!("{kind:?} has no instrument kind"));
            let mut inst = build(&parsed, rate).unwrap();
            assert_eq!((inst.name(), inst.sample_rate()), (kind.canonical_name(), rate));
            let (low, high) = kind.compass();
            let note = low + (high - low) / 3;
            inst.note_on(note, 100);
            let (mut l, mut r) = ([0.0f32; 480], [0.0f32; 480]);
            let mut sides = 0.0f64;
            let mut playing = 0.0f64;
            for _ in 0..24 {
                inst.render(&mut l, &mut r);
                sides += l.iter().zip(&r).map(|(a, b)| f64::from(a - b).powi(2)).sum::<f64>();
                playing += l.iter().chain(&r).map(|x| f64::from(x * x)).sum::<f64>();
            }
            let playing = (playing / (2.0 * 24.0 * 480.0)).sqrt() as f32;
            assert!(playing > 1e-3, "{kind:?} note {note} is silent: rms {playing}");
            assert!(sides > 0.0, "{kind:?} renders the same signal on both sides");
            inst.note_off(note);
            level(inst.as_mut(), 48_000);
            let after = level(inst.as_mut(), 4_800);
            assert!(after < 0.1 * playing, "{kind:?} rings on after note_off: {after} vs {playing}");
        }
    }

    #[test]
    fn shared_controls_reach_the_physical_model() {
        let mut quiet = PhysInstrumentAdapter::new(PhysicalKind::Violin, 48_000.0);
        quiet.control(Control::Volume, 0.0);
        quiet.note_on(67, 100);
        level(&mut quiet, 24_000);
        assert!(level(&mut quiet, 4_800) < 1e-4, "volume 0 mutes the violin");

        let mut held = PhysInstrumentAdapter::new(PhysicalKind::Vibraphone, 48_000.0);
        let mut damped = PhysInstrumentAdapter::new(PhysicalKind::Vibraphone, 48_000.0);
        held.control(Control::Sustain, 1.0);
        for inst in [&mut held, &mut damped] {
            inst.note_on(65, 100);
            level(inst, 4_800);
            inst.note_off(65);
            level(inst, 24_000);
        }
        let (held, damped) = (level(&mut held, 9_600), level(&mut damped, 9_600));
        assert!(held > 4.0 * damped, "the pedal holds the vibraphone bar: {held} vs {damped}");
    }

    #[test]
    fn breath_and_stopped_play_willow_flute_overtones_and_finger_stops() {
        assert_eq!((Control::parse("breath"), Control::parse("stopped")), (Some(Control::Breath), Some(Control::Stopped)));
        // Upward zero crossings a second of the held D4 tube, after it settles.
        let pitch = |breath: f32, stopped: f32| {
            let mut flute = PhysInstrumentAdapter::new(PhysicalKind::WillowFlute, 48_000.0);
            flute.control(Control::Stopped, stopped);
            flute.control(Control::Breath, breath);
            flute.note_on(62, 96);
            level(&mut flute, 14_400);
            let (mut l, mut r) = ([0.0f32; 480], [0.0f32; 480]);
            let (mut last, mut ups) = (0.0f32, 0u32);
            for _ in 0..20 {
                flute.render(&mut l, &mut r);
                for (a, b) in l.iter().zip(&r) {
                    let x = a + b;
                    ups += u32::from(last <= 0.0 && x > 0.0);
                    last = x;
                }
            }
            ups as f32 / 0.2
        };
        let (low, high, stopped) = (pitch(0.1, 0.0), pitch(0.9, 0.0), pitch(0.1, 1.0));
        assert!(high > 2.5 * low, "more breath overblows to a higher partial: {high} vs {low} Hz");
        assert!(stopped < 0.7 * low, "a stopped end drops the tube toward its octave below: {stopped} vs {low} Hz");
    }

    #[test]
    fn variations_are_repeatable_individuals_and_zero_is_the_reference() {
        let violin = parse_kind("violin", None).unwrap();
        let play = |mut inst: Box<dyn Instrument>| {
            inst.note_on(67, 100);
            let (mut l, mut r) = (vec![0.0f32; 9_600], vec![0.0f32; 9_600]);
            inst.render(&mut l, &mut r);
            l
        };
        let individual = |variation: u64| play(build_with_variation(&violin, 48_000.0, variation).unwrap());
        assert_eq!(individual(0), play(build(&violin, 48_000.0).unwrap()), "variation 0 is the reference violin");
        assert_eq!(individual(7), individual(7), "an individual violin is the same every time");
        assert_ne!(individual(7), individual(0), "a non-zero variation is its own violin");
        assert_ne!(individual(7), individual(8), "two variations are two violins");
    }
}
