#![forbid(unsafe_code)]
//! Clean-room physical-modeling acoustic instrument family built on
//! [`makepad_phys_dsp`].
//!
//! # Credit & Attribution
//! The breadth and physical-modeling direction of this instrument collection —
//! including the Nordic Willow Flute (*Pajupilli*), woodwinds, brass, plucked
//! and bowed strings, mallets, and convergent waveguide-hybrid Grand Piano —
//! is inspired by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work,
//! implemented from first-principles acoustic physics (waveguides, WDF passive
//! junctions, Stulov felt, Bernoulli/MSW nonlinear exciters, and orthotropic
//! modal/FDN resonators).
//!
//! # Real-Time Contract
//! All `PhysInstrument` methods (`note_on`, `note_off`, `control`,
//! `all_notes_off`, `render`, `is_active`) execute in bounded time with zero
//! heap allocations, zero locks, and zero I/O, using `f64` internal DSP state
//! and `f32` stereo audio I/O.
//!
//! # Registry
//! [`PhysicalKind`] names every instrument in the family: [`PhysicalKind::parse`]
//! resolves the names scores and synth patches use, and [`PhysicalKind::build`]
//! constructs one (allocating, so off the audio thread);
//! [`PhysicalKind::build_with_variation`] constructs an individual instrument
//! for ensembles.

pub mod bowed;
pub mod brass;
pub mod mallet;
pub mod piano;
pub mod plucked;
pub mod woodwind;

use bowed::{BowedInstrument, BowedKind};
use brass::{BrassInstrument, BrassKind};
use mallet::{MalletInstrument, MalletKind};
use plucked::{PluckedInstrument, PluckedKind};

/// Continuous physical controls normalised to musical units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysControl {
    /// Sustain / damper pedal (`0.0..=1.0`, half-pedalling supported).
    Sustain,
    /// Soft / una corda pedal (`0.0..=1.0`).
    Soft,
    /// Sostenuto pedal (`0.0..=1.0`).
    Sostenuto,
    /// Master channel volume (`0.0..=1.0`).
    Volume,
    /// Modulation wheel / vibrato depth / vibraphone fan speed (`0.0..=1.0`).
    Modulation,
    /// Pitch bend in semitones (`-12.0..=12.0`).
    PitchBend,
    /// Brightness / breath pressure / bow pressure trim (`0.0..=1.0`).
    Brightness,
    /// Direct breath or bow-drive pressure (`0.0..=1.0`, winds/brass/strings).
    Breath,
    /// End-stop state (`0.0` open .. `1.0` stopped, e.g. Willow Flute / Pajupilli).
    Stopped,
}

/// Unified real-time physical-modeling instrument contract.
pub trait PhysInstrument: Send {
    /// Short identifier (e.g. `"grand_piano"`, `"willow_flute"`, `"violin"`).
    fn name(&self) -> &str;
    /// Active sample rate in Hz.
    fn sample_rate(&self) -> f32;
    /// Trigger a note (`velocity` in `1..=127`; `0` is treated as `note_off`).
    fn note_on(&mut self, note: u8, velocity: u8);
    /// Release a note.
    fn note_off(&mut self, note: u8);
    /// Apply a continuous physical control; unsupported controls are ignored.
    fn control(&mut self, _control: PhysControl, _value: f32) {}
    /// Release all sounding notes and reset latched pedals.
    fn all_notes_off(&mut self);
    /// Render `out_l.len().min(out_r.len())` stereo frames, overwriting buffers.
    fn render(&mut self, out_l: &mut [f32], out_r: &mut [f32]);
    /// True while voices or body/room tails still carry audible energy.
    fn is_active(&self) -> bool {
        true
    }
}

/// Every physical-modeling instrument of the family, by kind.
///
/// The family — the Nordic Willow Flute (*Pajupilli*) above all — is inspired
/// by **Jyrki Alakuijala**'s `pajupilli` simulated-instrument work; every model
/// here is original clean-room `MIT OR Apache-2.0` Rust.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalKind {
    /// Convergent waveguide-hybrid 9-foot concert grand ([`piano::GrandPiano`]).
    GrandPiano,
    /// Nordic Willow Flute / *Pajupilli* overtone flute ([`woodwind::WillowFlute`]).
    WillowFlute,
    /// Transverse concert flute ([`woodwind::ConcertFlute`]).
    ConcertFlute,
    /// Cylindrical-bore clarinet ([`woodwind::Clarinet`]).
    Clarinet,
    /// Conical-bore alto saxophone ([`woodwind::Saxophone`]).
    Saxophone,
    /// Double-reed oboe ([`woodwind::Oboe`]).
    Oboe,
    /// Double-reed bassoon ([`woodwind::Bassoon`]).
    Bassoon,
    /// Lip-reed trumpet ([`BrassKind::Trumpet`]).
    Trumpet,
    /// Lip-reed French horn ([`BrassKind::FrenchHorn`]).
    FrenchHorn,
    /// Lip-reed tenor trombone ([`BrassKind::Trombone`]).
    Trombone,
    /// Lip-reed bass tuba ([`BrassKind::Tuba`]).
    Tuba,
    /// Classical nylon-string guitar ([`PluckedKind::NylonGuitar`]).
    NylonGuitar,
    /// Steel-string acoustic guitar ([`PluckedKind::SteelGuitar`]).
    SteelGuitar,
    /// Concert pedal harp ([`PluckedKind::ConcertHarp`]).
    ConcertHarp,
    /// Finnish kantele ([`PluckedKind::Kantele`]).
    Kantele,
    /// Bowed violin ([`BowedKind::Violin`]).
    Violin,
    /// Bowed viola ([`BowedKind::Viola`]).
    Viola,
    /// Bowed violoncello ([`BowedKind::Cello`]).
    Cello,
    /// Bowed double bass ([`BowedKind::Contrabass`]).
    Contrabass,
    /// Rosewood marimba ([`MalletKind::Marimba`]).
    Marimba,
    /// Aluminium vibraphone with fan tremolo ([`MalletKind::Vibraphone`]).
    Vibraphone,
    /// Steel-bar celesta ([`MalletKind::Celesta`]).
    Celesta,
    /// Steel-bar glockenspiel ([`MalletKind::Glockenspiel`]).
    Glockenspiel,
    /// Bronze tubular chimes ([`MalletKind::TubularChimes`]).
    TubularChimes,
}

/// Names [`PhysicalKind::parse`] accepts beyond each canonical name.
const ALIASES: &[(&str, PhysicalKind)] = &[
    ("phys_piano", PhysicalKind::GrandPiano),
    ("physical_grand", PhysicalKind::GrandPiano),
    ("pajupilli", PhysicalKind::WillowFlute),
    ("flute", PhysicalKind::ConcertFlute),
    ("sax", PhysicalKind::Saxophone),
    ("alto_sax", PhysicalKind::Saxophone),
    ("horn", PhysicalKind::FrenchHorn),
    ("guitar", PhysicalKind::NylonGuitar),
    ("classical_guitar", PhysicalKind::NylonGuitar),
    ("acoustic_guitar", PhysicalKind::SteelGuitar),
    ("harp", PhysicalKind::ConcertHarp),
    ("double_bass", PhysicalKind::Contrabass),
    ("vibe", PhysicalKind::Vibraphone),
    ("vibes", PhysicalKind::Vibraphone),
    ("chimes", PhysicalKind::TubularChimes),
    ("tubular_bells", PhysicalKind::TubularChimes),
];

/// `input` equals `name` ignoring ASCII case, with `' '` and `'-'` read as `'_'`.
fn same_name(input: &str, name: &str) -> bool {
    let fold = |b: u8| match b {
        b' ' | b'-' => b'_',
        _ => b.to_ascii_lowercase(),
    };
    input.len() == name.len() && input.bytes().zip(name.bytes()).all(|(a, b)| fold(a) == fold(b))
}

impl PhysicalKind {
    /// Every kind, in family order (piano, winds, brass, plucked, bowed, mallets).
    pub const ALL: &'static [PhysicalKind] = &[
        PhysicalKind::GrandPiano,
        PhysicalKind::WillowFlute,
        PhysicalKind::ConcertFlute,
        PhysicalKind::Clarinet,
        PhysicalKind::Saxophone,
        PhysicalKind::Oboe,
        PhysicalKind::Bassoon,
        PhysicalKind::Trumpet,
        PhysicalKind::FrenchHorn,
        PhysicalKind::Trombone,
        PhysicalKind::Tuba,
        PhysicalKind::NylonGuitar,
        PhysicalKind::SteelGuitar,
        PhysicalKind::ConcertHarp,
        PhysicalKind::Kantele,
        PhysicalKind::Violin,
        PhysicalKind::Viola,
        PhysicalKind::Cello,
        PhysicalKind::Contrabass,
        PhysicalKind::Marimba,
        PhysicalKind::Vibraphone,
        PhysicalKind::Celesta,
        PhysicalKind::Glockenspiel,
        PhysicalKind::TubularChimes,
    ];

    /// The kind a name selects: a canonical name, a display name or an alias
    /// (`"pajupilli"`, `"sax"`, `"double_bass"`, ...), ignoring ASCII case and
    /// reading spaces and hyphens as underscores.
    pub fn parse(name: &str) -> Option<PhysicalKind> {
        let name = name.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|kind| same_name(name, kind.canonical_name()) || same_name(name, kind.display_name()))
            .or_else(|| ALIASES.iter().find(|(alias, _)| same_name(name, alias)).map(|&(_, kind)| kind))
    }

    /// The other names [`Self::parse`] accepts for this kind (`"pajupilli"`, `"sax"`, ...).
    pub fn aliases(self) -> impl Iterator<Item = &'static str> {
        ALIASES.iter().filter(move |(_, kind)| *kind == self).map(|&(alias, _)| alias)
    }

    /// Snake-case identifier, equal to the built instrument's [`PhysInstrument::name`].
    pub const fn canonical_name(&self) -> &'static str {
        match self {
            PhysicalKind::GrandPiano => "grand_piano",
            PhysicalKind::WillowFlute => "willow_flute",
            PhysicalKind::ConcertFlute => "concert_flute",
            PhysicalKind::Clarinet => "clarinet",
            PhysicalKind::Saxophone => "saxophone",
            PhysicalKind::Oboe => "oboe",
            PhysicalKind::Bassoon => "bassoon",
            PhysicalKind::Trumpet => BrassKind::Trumpet.name(),
            PhysicalKind::FrenchHorn => BrassKind::FrenchHorn.name(),
            PhysicalKind::Trombone => BrassKind::Trombone.name(),
            PhysicalKind::Tuba => BrassKind::Tuba.name(),
            PhysicalKind::NylonGuitar => PluckedKind::NylonGuitar.name(),
            PhysicalKind::SteelGuitar => PluckedKind::SteelGuitar.name(),
            PhysicalKind::ConcertHarp => PluckedKind::ConcertHarp.name(),
            PhysicalKind::Kantele => PluckedKind::Kantele.name(),
            PhysicalKind::Violin => BowedKind::Violin.name(),
            PhysicalKind::Viola => BowedKind::Viola.name(),
            PhysicalKind::Cello => BowedKind::Cello.name(),
            PhysicalKind::Contrabass => BowedKind::Contrabass.name(),
            PhysicalKind::Marimba => MalletKind::Marimba.name(),
            PhysicalKind::Vibraphone => MalletKind::Vibraphone.name(),
            PhysicalKind::Celesta => MalletKind::Celesta.name(),
            PhysicalKind::Glockenspiel => MalletKind::Glockenspiel.name(),
            PhysicalKind::TubularChimes => MalletKind::TubularChimes.name(),
        }
    }

    /// Human-readable name for menus and catalogs.
    pub const fn display_name(&self) -> &'static str {
        match self {
            PhysicalKind::GrandPiano => "Grand Piano",
            PhysicalKind::WillowFlute => "Willow Flute",
            PhysicalKind::ConcertFlute => "Concert Flute",
            PhysicalKind::Clarinet => "Clarinet",
            PhysicalKind::Saxophone => "Alto Saxophone",
            PhysicalKind::Oboe => "Oboe",
            PhysicalKind::Bassoon => "Bassoon",
            PhysicalKind::Trumpet => "Trumpet",
            PhysicalKind::FrenchHorn => "French Horn",
            PhysicalKind::Trombone => "Trombone",
            PhysicalKind::Tuba => "Tuba",
            PhysicalKind::NylonGuitar => "Nylon Guitar",
            PhysicalKind::SteelGuitar => "Steel Guitar",
            PhysicalKind::ConcertHarp => "Concert Harp",
            PhysicalKind::Kantele => "Kantele",
            PhysicalKind::Violin => "Violin",
            PhysicalKind::Viola => "Viola",
            PhysicalKind::Cello => "Cello",
            PhysicalKind::Contrabass => "Contrabass",
            PhysicalKind::Marimba => "Marimba",
            PhysicalKind::Vibraphone => "Vibraphone",
            PhysicalKind::Celesta => "Celesta",
            PhysicalKind::Glockenspiel => "Glockenspiel",
            PhysicalKind::TubularChimes => "Tubular Chimes",
        }
    }

    /// Playable MIDI compass `(low, high)`.
    pub const fn compass(&self) -> (u8, u8) {
        match self {
            PhysicalKind::GrandPiano => (piano::PIANO_MIN_NOTE, piano::PIANO_MAX_NOTE),
            PhysicalKind::WillowFlute => (62, 98),  // D4 .. D7
            PhysicalKind::ConcertFlute => (60, 96), // C4 .. C7
            PhysicalKind::Clarinet => (50, 91),     // D3 .. G6
            PhysicalKind::Saxophone => (49, 80),    // Db3 .. Ab5
            PhysicalKind::Oboe => (58, 91),         // Bb3 .. G6
            PhysicalKind::Bassoon => (34, 75),      // Bb1 .. Eb5
            PhysicalKind::Trumpet => (52, 84),      // E3 .. C6
            PhysicalKind::FrenchHorn => (41, 77),   // F2 .. F5
            PhysicalKind::Trombone => (40, 70),     // E2 .. Bb4
            PhysicalKind::Tuba => (26, 65),         // D1 .. F4
            PhysicalKind::NylonGuitar => PluckedKind::NylonGuitar.compass(),
            PhysicalKind::SteelGuitar => PluckedKind::SteelGuitar.compass(),
            PhysicalKind::ConcertHarp => PluckedKind::ConcertHarp.compass(),
            PhysicalKind::Kantele => PluckedKind::Kantele.compass(),
            PhysicalKind::Violin => BowedKind::Violin.compass(),
            PhysicalKind::Viola => BowedKind::Viola.compass(),
            PhysicalKind::Cello => BowedKind::Cello.compass(),
            PhysicalKind::Contrabass => BowedKind::Contrabass.compass(),
            PhysicalKind::Marimba => MalletKind::Marimba.compass(),
            PhysicalKind::Vibraphone => MalletKind::Vibraphone.compass(),
            PhysicalKind::Celesta => MalletKind::Celesta.compass(),
            PhysicalKind::Glockenspiel => MalletKind::Glockenspiel.compass(),
            PhysicalKind::TubularChimes => MalletKind::TubularChimes.compass(),
        }
    }

    /// Construct the reference instrument at `sample_rate` Hz. Allocates every
    /// voice, delay line and resonator up front: call it off the audio thread.
    pub fn build(&self, sample_rate: f32) -> Box<dyn PhysInstrument> {
        self.build_with_variation(sample_rate, 0)
    }

    /// Construct one individual instrument of this kind: a non-zero `variation`
    /// gives it its own small differences of body, bore or bar and its own
    /// player randomness (breath, bow, touch), so two violins or two flutes in
    /// one ensemble are two instruments with two players rather than clones.
    /// `0` is the reference instrument [`PhysicalKind::build`] makes. Tuning
    /// stays exact either way. Allocates: call it off the audio thread.
    pub fn build_with_variation(&self, sample_rate: f32, variation: u64) -> Box<dyn PhysInstrument> {
        match self {
            PhysicalKind::GrandPiano => Box::new(piano::GrandPiano::with_variation(sample_rate, variation)),
            PhysicalKind::WillowFlute => Box::new(woodwind::WillowFlute::with_variation(sample_rate, variation)),
            PhysicalKind::ConcertFlute => Box::new(woodwind::ConcertFlute::with_variation(sample_rate, variation)),
            PhysicalKind::Clarinet => Box::new(woodwind::Clarinet::with_variation(sample_rate, variation)),
            PhysicalKind::Saxophone => Box::new(woodwind::Saxophone::with_variation(sample_rate, variation)),
            PhysicalKind::Oboe => Box::new(woodwind::Oboe::with_variation(sample_rate, variation)),
            PhysicalKind::Bassoon => Box::new(woodwind::Bassoon::with_variation(sample_rate, variation)),
            PhysicalKind::Trumpet => Box::new(BrassInstrument::with_variation(BrassKind::Trumpet, sample_rate, variation)),
            PhysicalKind::FrenchHorn => Box::new(BrassInstrument::with_variation(BrassKind::FrenchHorn, sample_rate, variation)),
            PhysicalKind::Trombone => Box::new(BrassInstrument::with_variation(BrassKind::Trombone, sample_rate, variation)),
            PhysicalKind::Tuba => Box::new(BrassInstrument::with_variation(BrassKind::Tuba, sample_rate, variation)),
            PhysicalKind::NylonGuitar => Box::new(PluckedInstrument::with_variation(PluckedKind::NylonGuitar, sample_rate, variation)),
            PhysicalKind::SteelGuitar => Box::new(PluckedInstrument::with_variation(PluckedKind::SteelGuitar, sample_rate, variation)),
            PhysicalKind::ConcertHarp => Box::new(PluckedInstrument::with_variation(PluckedKind::ConcertHarp, sample_rate, variation)),
            PhysicalKind::Kantele => Box::new(PluckedInstrument::with_variation(PluckedKind::Kantele, sample_rate, variation)),
            PhysicalKind::Violin => Box::new(BowedInstrument::with_variation(BowedKind::Violin, sample_rate, variation)),
            PhysicalKind::Viola => Box::new(BowedInstrument::with_variation(BowedKind::Viola, sample_rate, variation)),
            PhysicalKind::Cello => Box::new(BowedInstrument::with_variation(BowedKind::Cello, sample_rate, variation)),
            PhysicalKind::Contrabass => Box::new(BowedInstrument::with_variation(BowedKind::Contrabass, sample_rate, variation)),
            PhysicalKind::Marimba => Box::new(MalletInstrument::with_variation(MalletKind::Marimba, sample_rate, variation)),
            PhysicalKind::Vibraphone => Box::new(MalletInstrument::with_variation(MalletKind::Vibraphone, sample_rate, variation)),
            PhysicalKind::Celesta => Box::new(MalletInstrument::with_variation(MalletKind::Celesta, sample_rate, variation)),
            PhysicalKind::Glockenspiel => Box::new(MalletInstrument::with_variation(MalletKind::Glockenspiel, sample_rate, variation)),
            PhysicalKind::TubularChimes => Box::new(MalletInstrument::with_variation(MalletKind::TubularChimes, sample_rate, variation)),
        }
    }
}

/// Convert MIDI note number to 12-TET frequency in Hz (`A4 = 69 -> 440 Hz`).
#[inline]
pub fn midi_to_hz(note: u8) -> f64 {
    440.0 * 2.0_f64.powf((f64::from(note) - 69.0) / 12.0)
}

/// Convert MIDI velocity (`0..=127`) to normalised `[0.0, 1.0]`.
#[inline]
pub fn velocity_norm(velocity: u8) -> f64 {
    (f64::from(velocity.min(127))) / 127.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_helpers_exact() {
        assert!((midi_to_hz(69) - 440.0).abs() < 1e-12);
        assert!((midi_to_hz(57) - 220.0).abs() < 1e-12);
        assert!((velocity_norm(127) - 1.0).abs() < 1e-12);
        assert_eq!(velocity_norm(0), 0.0);
    }

    #[test]
    fn every_kind_parses_by_each_name_and_builds_under_its_canonical_name() {
        assert_eq!(PhysicalKind::ALL.len(), 24);
        for (i, kind) in PhysicalKind::ALL.iter().enumerate() {
            assert!(!PhysicalKind::ALL[..i].contains(kind), "{kind:?} listed twice");
            assert_eq!(PhysicalKind::parse(kind.canonical_name()), Some(*kind));
            assert_eq!(PhysicalKind::parse(kind.display_name()), Some(*kind));
            assert_eq!(PhysicalKind::parse(&kind.display_name().to_ascii_uppercase()), Some(*kind));
            for alias in kind.aliases() {
                assert_eq!(PhysicalKind::parse(alias), Some(*kind), "{alias}");
            }
            let (low, high) = kind.compass();
            assert!(low < high && high <= 127, "{kind:?} compass {low}..{high}");
            let inst = kind.build(48_000.0);
            assert_eq!((inst.name(), inst.sample_rate()), (kind.canonical_name(), 48_000.0));
        }
        for (name, kind) in [
            ("Pajupilli", PhysicalKind::WillowFlute),
            ("physical grand", PhysicalKind::GrandPiano),
            ("phys-piano", PhysicalKind::GrandPiano),
            ("FLUTE", PhysicalKind::ConcertFlute),
            ("alto_sax", PhysicalKind::Saxophone),
            ("horn", PhysicalKind::FrenchHorn),
            ("guitar", PhysicalKind::NylonGuitar),
            ("acoustic guitar", PhysicalKind::SteelGuitar),
            ("harp", PhysicalKind::ConcertHarp),
            ("double_bass", PhysicalKind::Contrabass),
            ("vibe", PhysicalKind::Vibraphone),
            (" tubular_bells ", PhysicalKind::TubularChimes),
        ] {
            assert_eq!(PhysicalKind::parse(name), Some(kind), "{name}");
        }
        for name in ["", "piano_", "kazoo", "grand__piano", "harpsichord"] {
            assert_eq!(PhysicalKind::parse(name), None, "{name}");
        }
    }

    /// Renders `secs` of `inst` at 48 kHz in 256-frame blocks: (RMS over both
    /// channels from `skip` seconds on, peak over all of it).
    fn level(inst: &mut dyn PhysInstrument, secs: f64, skip: f64) -> (f64, f32) {
        let (mut l, mut r) = ([0.0f32; 256], [0.0f32; 256]);
        let (frames, skip) = ((secs * 48_000.0) as usize, (skip * 48_000.0) as usize);
        let (mut energy, mut peak, mut at) = (0.0f64, 0.0f32, 0usize);
        while at < frames {
            inst.render(&mut l, &mut r);
            for (i, (a, b)) in l.iter().zip(&r).enumerate() {
                if at + i >= skip {
                    energy += f64::from(a * a) + f64::from(b * b);
                }
                peak = peak.max(a.abs()).max(b.abs());
            }
            at += l.len();
        }
        ((energy / (2 * (frames - skip)) as f64).sqrt(), peak)
    }

    /// The audition renderer's level survey: one v80 note two fifths into the
    /// compass, RMS over 0.2..1.2 s. The 24 models span at most 6 dB around
    /// -23 dBFS, and normal playing (a v110 note, a v96 triad with the sustain
    /// pedal down) never reaches the -1 dBFS output clipper. The grand piano
    /// sits lowest: its window falls in the prompt decay of its drifting
    /// unisons, and a louder gain would put its v96 triad into the clipper.
    #[test]
    fn every_kind_plays_mezzo_forte_at_one_loudness_without_reaching_the_clipper() {
        let db = |x: f64| 20.0 * x.max(1e-12).log10();
        let levels: Vec<(PhysicalKind, f64, f32)> = std::thread::scope(|scope| {
            let runs: Vec<_> = PhysicalKind::ALL
                .iter()
                .map(|&kind| {
                    scope.spawn(move || {
                        let (low, high) = kind.compass();
                        let note = low + (high - low) * 2 / 5;
                        let mut inst = kind.build(48_000.0);
                        inst.note_on(note, 80);
                        let (rms, _) = level(inst.as_mut(), 1.2, 0.2);
                        let mut loud = kind.build(48_000.0);
                        loud.note_on(note, 110);
                        let (_, single) = level(loud.as_mut(), 0.8, 0.0);
                        let mut chord = kind.build(48_000.0);
                        chord.control(PhysControl::Sustain, 1.0);
                        for step in [0, 4, 7] {
                            chord.note_on((note + step).min(high), 96);
                        }
                        let (_, triad) = level(chord.as_mut(), 0.8, 0.0);
                        (kind, db(rms), single.max(triad))
                    })
                })
                .collect();
            runs.into_iter().map(|run| run.join().unwrap()).collect()
        });
        for &(kind, rms_db, peak) in &levels {
            println!("{:<15} mezzo-forte {rms_db:+6.1} dBFS, normal-play peak {peak:.3}", kind.canonical_name());
        }
        let mut failures = Vec::new();
        for &(kind, rms_db, peak) in &levels {
            if !(-29.0..=-20.0).contains(&rms_db) {
                failures.push(format!("{kind:?}: mezzo-forte note at {rms_db:.1} dBFS, outside -29..-20 dBFS"));
            }
            if peak >= 0.85 {
                failures.push(format!("{kind:?}: normal playing peaks at {peak:.3}, into the output clipper"));
            }
        }
        let (min, max) = levels.iter().fold((f64::MAX, f64::MIN), |(lo, hi), &(_, x, _)| (lo.min(x), hi.max(x)));
        if max - min > 6.0 {
            failures.push(format!("mezzo-forte levels span {:.1} dB", max - min));
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// Variation 0 is the reference instrument `build` makes; a seeded build is
    /// an individual instrument that sounds different yet keeps its loudness
    /// within 2 dB, averaged over eight notes so one note's own touch (bow,
    /// pluck, strike or breath randomness) does not count.
    #[test]
    fn every_kind_builds_individual_instruments_at_the_reference_loudness() {
        let db = |x: f64| 10.0 * x.max(1e-24).log10();
        std::thread::scope(|scope| {
            for &kind in PhysicalKind::ALL {
                scope.spawn(move || {
                    let (low, high) = kind.compass();
                    let span = high - low;
                    let notes: [u8; 8] = std::array::from_fn(|i| low + (span as usize * (2 + i) / 11) as u8);
                    let play = |mut inst: Box<dyn PhysInstrument>, note: u8| {
                        inst.note_on(note, 80);
                        let (mut l, mut r) = (vec![0.0f32; 24_000], vec![0.0f32; 24_000]);
                        for (cl, cr) in l.chunks_mut(256).zip(r.chunks_mut(256)) {
                            inst.render(cl, cr);
                        }
                        (l, r)
                    };
                    // Mean power from 0.1 s on, over the notes.
                    let power = |seed: u64| {
                        let mut sum = 0.0;
                        for &note in &notes {
                            let (l, r) = play(kind.build_with_variation(48_000.0, seed), note);
                            sum += l[4800..].iter().chain(&r[4800..]).map(|x| f64::from(x * x)).sum::<f64>();
                        }
                        sum
                    };
                    let reference = play(kind.build(48_000.0), notes[2]);
                    assert!(play(kind.build_with_variation(48_000.0, 0), notes[2]) == reference, "{kind:?}: variation 0 is not the reference instrument");
                    let reference_power = power(0);
                    for seed in [7u64, 0x5eed_0001] {
                        assert!(play(kind.build_with_variation(48_000.0, seed), notes[2]) != reference, "{kind:?}: seed {seed} plays a clone of the reference");
                        let shift = db(power(seed)) - db(reference_power);
                        assert!(shift.abs() < 2.0, "{kind:?}: seed {seed} moves the mezzo-forte level by {shift:+.2} dB");
                    }
                });
            }
        });
    }

    #[test]
    fn every_kind_plays_its_whole_compass_at_the_lowest_and_highest_sample_rates() {
        let (mut l, mut r) = ([0.0f32; 32], [0.0f32; 32]);
        for rate in [makepad_phys_dsp::MIN_SAMPLE_RATE as f32, 96_000.0] {
            for kind in PhysicalKind::ALL {
                let mut inst = kind.build(rate);
                let (low, high) = kind.compass();
                for note in low..=high {
                    inst.note_on(note, 127);
                    inst.render(&mut l, &mut r);
                    inst.note_off(note);
                    assert!(l.iter().chain(&r).all(|x| x.is_finite()), "{kind:?} note {note} at {rate} Hz");
                }
            }
        }
    }
}
