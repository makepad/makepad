//! Concert Grand II on the shared instrument interface.

use crate::instrument::{Control, Instrument};
use makepad_piano_concert::{scale, ConcertPiano, PianoEvent, PRESET_NAME};

pub struct ConcertPianoInstrument {
    piano: ConcertPiano,
}

impl ConcertPianoInstrument {
    pub const PRESET: &'static str = PRESET_NAME;

    /// Designs the instrument off the audio thread.
    pub fn new(rate: f32) -> Self {
        Self { piano: ConcertPiano::new(rate) }
    }
}

impl Instrument for ConcertPianoInstrument {
    fn name(&self) -> &str {
        "piano"
    }

    fn sample_rate(&self) -> f32 {
        self.piano.sample_rate()
    }

    fn note_on(&mut self, key: u8, velocity: u8) {
        self.piano.apply_event(PianoEvent::NoteOn { key, velocity: velocity.min(127) });
    }

    fn note_off(&mut self, key: u8) {
        self.piano.apply_event(PianoEvent::NoteOff { key });
    }

    fn control(&mut self, control: Control, value: f32) {
        let value = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
        match control {
            Control::Sustain => self.piano.apply_event(PianoEvent::Sustain { value }),
            Control::Soft => self.piano.apply_event(PianoEvent::SoftPedal { on: value >= 0.5 }),
            Control::Sostenuto => self.piano.apply_event(PianoEvent::Sostenuto { on: value >= 0.5 }),
            Control::Volume => self.piano.set_master_gain(2.0 * value),
            _ => {}
        }
    }

    fn all_notes_off(&mut self) {
        self.control(Control::Sustain, 0.0);
        self.control(Control::Sostenuto, 0.0);
        for key in scale::FIRST_KEY..=scale::LAST_KEY {
            self.note_off(key);
        }
    }

    fn render(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len());
        self.piano.process(&[], &mut left[..n], &mut right[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instruments::{build, parse_kind, PianoInstrument};

    #[test]
    fn the_concert_grand_ii_preset_plays_and_damps() {
        assert!(PianoInstrument::preset_names().any(|name| name == PRESET_NAME));
        assert!(PianoInstrument::has_preset("concert grand ii"));
        let kind = parse_kind("piano", Some("concert grand ii")).unwrap();
        let mut piano = build(&kind, 48_000.0).unwrap();
        assert_eq!((piano.name(), piano.sample_rate()), ("piano", 48_000.0));
        let level = |piano: &mut dyn Instrument, blocks| {
            let (mut l, mut r) = ([0.0; 256], [0.0; 256]);
            let mut energy = 0.0;
            for _ in 0..blocks {
                piano.render(&mut l, &mut r);
                assert!(l.iter().chain(&r).all(|s| s.is_finite()));
                energy += l.iter().chain(&r).map(|s| s * s).sum::<f32>();
            }
            (energy / (blocks * 512) as f32).sqrt()
        };
        piano.note_on(60, 100);
        piano.control(Control::Sustain, 1.0);
        assert!(level(&mut *piano, 20) > 0.001);
        piano.note_off(60);
        let held = level(&mut *piano, 40);
        piano.all_notes_off();
        level(&mut *piano, 120);
        assert!(level(&mut *piano, 20) < 0.2 * held, "released dampers");
        piano.control(Control::Volume, 0.0);
        piano.note_on(60, 127);
        assert_eq!(level(&mut *piano, 20), 0.0);
        piano.control(Control::Volume, 0.5);
        assert!(level(&mut *piano, 20) > 0.001);
    }
}
